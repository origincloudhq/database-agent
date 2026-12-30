/*
 * The extension statements of the engine images, in place of supautils' own
 * handling of them. Two rules:
 *
 * 1. A member of the privileged role runs them as the superuser for the listed
 *    extensions, and only in a database it owns. Anywhere else they are
 *    PostgreSQL's to decide, as for any other role.
 *
 * 2. No script of an extension runs, for anyone but a superuser, with an object
 *    on its search_path that is not a superuser's. PostgreSQL runs a script
 *    with the extension's schema, those of the extensions it requires, and
 *    pg_temp on the path. So every extension goes into one schema that is the
 *    superuser's and that no one else can create in, whatever the statement
 *    says; that schema and the required ones must hold the superuser's objects
 *    alone, and the session must have no temporary objects. Nor is an extension
 *    moved or updated with a member that is someone else's, or dropped with one
 *    as the superuser. This holds for every role: PostgreSQL itself runs a
 *    trusted extension's script as the superuser.
 *
 * Before an elevated statement is checked, what the checks look at is locked
 * until its transaction ends (lock_extension, lock_object_catalogs), the
 * extensions its script relies on included, waiting only so long for each lock
 * (lock_for_script); and it creates no extension but the one it names. All take
 * those locks in one order (lock_extensions), so that two of them do not
 * deadlock on them. The locks keep later changes out, not earlier ones of
 * transactions still open: the checks read the catalogs with a dirty snapshot
 * (dirty_rows), which shows those too.
 */
#include "origin_extensions.h"

#include <access/genam.h>
#include <access/htup_details.h>
#include <access/table.h>
#include <access/xact.h>
#include <catalog/dependency.h>
#include <catalog/namespace.h>
#include <catalog/pg_class.h>
#include <catalog/pg_collation.h>
#include <catalog/pg_conversion.h>
#include <catalog/pg_database.h>
#include <catalog/pg_depend.h>
#include <catalog/pg_extension.h>
#include <catalog/pg_namespace.h>
#include <catalog/pg_opclass.h>
#include <catalog/pg_operator.h>
#include <catalog/pg_opfamily.h>
#include <catalog/pg_proc.h>
#include <catalog/pg_shdepend.h>
#include <catalog/pg_statistic_ext.h>
#include <catalog/pg_ts_config.h>
#include <catalog/pg_ts_dict.h>
#include <catalog/pg_type.h>
#include <commands/defrem.h>
#include <commands/extension.h>
#include <executor/spi.h>
#include <nodes/makefuncs.h>
#include <storage/lmgr.h>
#include <storage/proc.h>
#include <utils/acl.h>
#include <utils/builtins.h>
#include <utils/fmgroids.h>
#include <utils/guc.h>
#include <utils/rel.h>
#include <utils/snapmgr.h>
#include <utils/syscache.h>

#include "utils.h"

/* The schema the extensions are installed in. */
#define ORIGIN_SCHEMA "extensions"

/*
 * The longest an elevated statement waits for each lock it takes before its
 * checks, in milliseconds. While it waits for a catalog, those that want to
 * write to that catalog wait behind it. Longer than the default
 * deadlock_timeout, after which an autovacuum in the way is canceled.
 */
#define ORIGIN_LOCK_TIMEOUT "3000"
#define ORIGIN_LOCK_TIMEOUT_MS 3000

/*
 * Runs a query of this file, with nothing of the caller's on the search_path.
 * Returns the first column of its rows, in the current memory context.
 *
 * It reads with the latest snapshot: the statement acts on the catalog as it is
 * now, which in a REPEATABLE READ transaction its own snapshot no longer shows.
 * SPI takes the pushed snapshot only for a read-only query; for any other one it
 * takes the transaction's.
 */
static List *run(const char *sql, const char *arg, bool read_only) {
  MemoryContext caller = CurrentMemoryContext;
  Oid           types[1] = {TEXTOID};
  Datum         values[1];
  List         *result = NIL;
  int           nestlevel = NewGUCNestLevel();

  (void)set_config_option("search_path", "pg_catalog, pg_temp", PGC_USERSET,
                          PGC_S_SESSION, GUC_ACTION_SAVE, true, 0, false);
  PushActiveSnapshot(read_only ? GetLatestSnapshot()
                               : GetTransactionSnapshot());
  if (SPI_connect() != SPI_OK_CONNECT) elog(ERROR, "SPI_connect failed");

  values[0] = arg != NULL ? CStringGetTextDatum(arg) : (Datum)0;
  if (SPI_execute_with_args(sql, arg != NULL ? 1 : 0, types, values, NULL,
                            read_only, 0) < 0)
    elog(ERROR, "SPI_execute failed: %s", sql);

  for (uint64 i = 0; SPI_tuptable != NULL && i < SPI_processed; i++) {
    char *value =
        SPI_getvalue(SPI_tuptable->vals[i], SPI_tuptable->tupdesc, 1);
    MemoryContext spi = MemoryContextSwitchTo(caller);

    result = lappend(result, pstrdup(value));
    MemoryContextSwitchTo(spi);
  }

  SPI_finish();
  PopActiveSnapshot();
  AtEOXact_GUC(true, nestlevel);
  return result;
}

static List *query(const char *sql, const char *arg) {
  return run(sql, arg, true);
}

/* The catalogs of the objects in a schema that have an owner. */
static const struct {
  Oid        catalog;
  AttrNumber namespace;
  AttrNumber owner;
} object_kinds[] = {
    {RelationRelationId, Anum_pg_class_relnamespace, Anum_pg_class_relowner},
    {ProcedureRelationId, Anum_pg_proc_pronamespace, Anum_pg_proc_proowner},
    {TypeRelationId, Anum_pg_type_typnamespace, Anum_pg_type_typowner},
    {OperatorRelationId, Anum_pg_operator_oprnamespace,
     Anum_pg_operator_oprowner},
    {OperatorClassRelationId, Anum_pg_opclass_opcnamespace,
     Anum_pg_opclass_opcowner},
    {OperatorFamilyRelationId, Anum_pg_opfamily_opfnamespace,
     Anum_pg_opfamily_opfowner},
    {CollationRelationId, Anum_pg_collation_collnamespace,
     Anum_pg_collation_collowner},
    {ConversionRelationId, Anum_pg_conversion_connamespace,
     Anum_pg_conversion_conowner},
    {TSConfigRelationId, Anum_pg_ts_config_cfgnamespace,
     Anum_pg_ts_config_cfgowner},
    {TSDictionaryRelationId, Anum_pg_ts_dict_dictnamespace,
     Anum_pg_ts_dict_dictowner},
    {StatisticExtRelationId, Anum_pg_statistic_ext_stxnamespace,
     Anum_pg_statistic_ext_stxowner},
};

/*
 * Keeps others from writing to the catalogs of schemas and of object_kinds
 * until the transaction ends. No lock on a schema keeps objects out of it:
 * creating a function, say, takes none. A writer releases its lock on a catalog
 * before its transaction ends, so this does not wait for those that already
 * wrote: dirty_rows shows what they did. The mode conflicts with itself, so
 * that of two statements that run scripts one waits for the other, rather than
 * both deadlocking on the catalogs their scripts write.
 */
static void lock_object_catalogs(void) {
  LockRelationOid(NamespaceRelationId, ShareRowExclusiveLock);
  for (size_t i = 0; i < lengthof(object_kinds); i++)
    LockRelationOid(object_kinds[i].catalog, ShareRowExclusiveLock);
}

/*
 * The rows of a catalog that match the keys, in every version that is or may
 * yet become the current one: a dirty snapshot shows what open transactions
 * inserted, and still shows what they deleted or replaced. A check that passes
 * all of them holds however those transactions end.
 */
static List *dirty_rows(Oid catalog, Oid index, int nkeys, ScanKey keys,
                        TupleDesc *desc) {
  Relation     relation = table_open(catalog, AccessShareLock);
  SnapshotData dirty;
  SysScanDesc  scan;
  HeapTuple    tuple;
  List        *rows = NIL;

  InitDirtySnapshot(dirty);
  scan = systable_beginscan(relation, index, OidIsValid(index), &dirty, nkeys,
                            keys);
  while (HeapTupleIsValid(tuple = systable_getnext(scan)))
    rows = lappend(rows, heap_copytuple(tuple));
  systable_endscan(scan);
  if (desc != NULL) *desc = CreateTupleDescCopy(RelationGetDescr(relation));
  table_close(relation, AccessShareLock);
  return rows;
}

static List *extension_rows(const char *name) {
  ScanKeyData key;

  ScanKeyInit(&key, Anum_pg_extension_extname, BTEqualStrategyNumber, F_NAMEEQ,
              CStringGetDatum(name));
  return dirty_rows(ExtensionRelationId, ExtensionNameIndexId, 1, &key, NULL);
}

/*
 * Keeps ALTER EXTENSION ... ADD and DROP, which take the same lock, off the
 * extension until the transaction ends. Where there is none, none is created
 * until then either, and one that an open transaction is creating is refused:
 * the statement must not come upon one that was not checked.
 */
static void lock_extension(const char *name) {
  for (;;) {
    Oid extension = get_extension_oid(name, true);

    if (!OidIsValid(extension)) {
      LockRelationOid(ExtensionRelationId, ShareRowExclusiveLock);
      if (OidIsValid(get_extension_oid(name, true))) continue;
      if (extension_rows(name) != NIL)
        ereport(ERROR,
                (errcode(ERRCODE_OBJECT_IN_USE),
                 errmsg("extension \"%s\" is being created", name),
                 errhint("Try again once that transaction has ended.")));
      return;
    }
    LockDatabaseObject(ExtensionRelationId, extension, 0, AccessExclusiveLock);
    /* Another session can have dropped it while this one waited. */
    if (get_extension_oid(name, true) == extension) return;
    UnlockDatabaseObject(ExtensionRelationId, extension, 0,
                         AccessExclusiveLock);
  }
}

/* Makes the schema, in a database that does not have it yet. */
static void ensure_schema(void) {
  if (OidIsValid(get_namespace_oid(ORIGIN_SCHEMA, true))) return;

  RUN_ELEVATED(NULL,
               run("CREATE SCHEMA " ORIGIN_SCHEMA, NULL, false);
               run("GRANT USAGE ON SCHEMA " ORIGIN_SCHEMA " TO PUBLIC", NULL,
                   false));
  CommandCounterIncrement();
}

/* The schema the extensions are installed in, which must be there. */
static Oid extensions_schema(void) {
  Oid schema = get_namespace_oid(ORIGIN_SCHEMA, true);

  if (!OidIsValid(schema))
    ereport(ERROR,
            (errcode(ERRCODE_UNDEFINED_SCHEMA),
             errmsg("schema \"" ORIGIN_SCHEMA "\" does not exist"),
             errhint("The admin makes it, with the first extension it creates "
                     "in, or moves to, a database it owns.")));
  return schema;
}

/* Whether a version of a pg_namespace row is the superuser's alone. */
static bool is_superusers_alone(HeapTuple tuple, TupleDesc desc) {
  Datum datum;
  bool  isnull;
  bool  safe;

  safe = superuser_arg(((Form_pg_namespace)GETSTRUCT(tuple))->nspowner);
  datum = heap_getattr(tuple, Anum_pg_namespace_nspacl, desc, &isnull);
  if (!isnull) {
/* PostgreSQL's array macros mix signedness, which the build makes an error. */
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wsign-compare"
    Acl     *acl = DatumGetAclP(datum);
    AclItem *items = ACL_DAT(acl);
#pragma GCC diagnostic pop

    for (int i = 0; i < ACL_NUM(acl); i++) {
      if ((ACLITEM_GET_PRIVS(items[i]) & ACL_CREATE) == 0) continue;
      if (items[i].ai_grantee == ACL_ID_PUBLIC ||
          !superuser_arg(items[i].ai_grantee))
        safe = false;
    }
  }
  return safe;
}

/*
 * Refuses a schema that anyone but a superuser owns or can create in, or may
 * once an open transaction commits, and one whose name is passing to another.
 */
static void require_superusers_schema(Oid schema) {
  char     *name = get_namespace_name(schema);
  TupleDesc desc;
  List     *rows;
  ListCell *lc;
  bool      safe = true;

  if (name == NULL) elog(ERROR, "schema %u does not exist", schema);

  /* A long ACL is stored out of line, and read with a snapshot. */
  PushActiveSnapshot(GetLatestSnapshot());
  rows = dirty_rows(NamespaceRelationId, InvalidOid, 0, NULL, &desc);
  foreach (lc, rows) {
    HeapTuple         tuple = lfirst(lc);
    Form_pg_namespace form = (Form_pg_namespace)GETSTRUCT(tuple);
    bool              named = strcmp(NameStr(form->nspname), name) == 0;

    if (form->oid != schema && !named) continue;
    if (form->oid != schema || !is_superusers_alone(tuple, desc)) safe = false;
  }
  PopActiveSnapshot();

  if (!safe)
    ereport(ERROR,
            (errcode(ERRCODE_INSUFFICIENT_PRIVILEGE),
             errmsg("schema \"%s\" is not the superuser's alone",
                    name),
             errdetail("Extensions are installed and updated only in schemas "
                       "no one else can create objects in."),
             errhint("Rename or drop the schema, the extension's one is made "
                     "again.")));
}

/*
 * Refuses a schema that holds an object of anyone but a superuser, however it
 * got there. pg_ts_parser and pg_ts_template have no owner: only a superuser
 * makes or moves one.
 */
static void require_superusers_objects(Oid schema) {
  bool safe = true;

  for (size_t i = 0; safe && i < lengthof(object_kinds); i++) {
    ScanKeyData key;
    TupleDesc   desc;
    List       *rows;
    ListCell   *lc;

    ScanKeyInit(&key, object_kinds[i].namespace, BTEqualStrategyNumber,
                F_OIDEQ, ObjectIdGetDatum(schema));
    rows = dirty_rows(object_kinds[i].catalog, InvalidOid, 1, &key, &desc);
    foreach (lc, rows) {
      bool  isnull;
      Datum owner =
          heap_getattr(lfirst(lc), object_kinds[i].owner, desc, &isnull);

      if (!superuser_arg(DatumGetObjectId(owner))) safe = false;
    }
  }

  if (!safe)
    ereport(ERROR,
            (errcode(ERRCODE_INSUFFICIENT_PRIVILEGE),
             errmsg("schema \"%s\" holds objects that are not a superuser's",
                    get_namespace_name(schema)),
             errdetail("An extension's script could find them."),
             errhint("Move them to another schema, or drop them.")));
}

/*
 * Whether an object of this database is, or may become, a role's that is not a
 * superuser. pg_shdepend names the owner of every object but the bootstrap
 * superuser's.
 */
static bool has_other_owner(Oid class, Oid object) {
  ScanKeyData keys[3];
  List       *rows;
  ListCell   *lc;

  ScanKeyInit(&keys[0], Anum_pg_shdepend_dbid, BTEqualStrategyNumber, F_OIDEQ,
              ObjectIdGetDatum(MyDatabaseId));
  ScanKeyInit(&keys[1], Anum_pg_shdepend_classid, BTEqualStrategyNumber,
              F_OIDEQ, ObjectIdGetDatum(class));
  ScanKeyInit(&keys[2], Anum_pg_shdepend_objid, BTEqualStrategyNumber, F_OIDEQ,
              ObjectIdGetDatum(object));
  rows = dirty_rows(SharedDependRelationId, SharedDependDependerIndexId, 3,
                    keys, NULL);
  foreach (lc, rows) {
    Form_pg_shdepend row = (Form_pg_shdepend)GETSTRUCT((HeapTuple)lfirst(lc));

    if (row->deptype == SHARED_DEPENDENCY_OWNER && !superuser_arg(row->refobjid))
      return true;
  }
  return false;
}

/* Refuses an extension with a member that is not a superuser's. */
static void require_superusers_members(const char *name) {
  List     *extensions = extension_rows(name);
  ListCell *extension;

  foreach (extension, extensions) {
    ScanKeyData keys[2];
    List       *members;
    ListCell   *lc;

    ScanKeyInit(&keys[0], Anum_pg_depend_refclassid, BTEqualStrategyNumber,
                F_OIDEQ, ObjectIdGetDatum(ExtensionRelationId));
    ScanKeyInit(
        &keys[1], Anum_pg_depend_refobjid, BTEqualStrategyNumber, F_OIDEQ,
        ObjectIdGetDatum(
            ((Form_pg_extension)GETSTRUCT((HeapTuple)lfirst(extension)))->oid));
    members = dirty_rows(DependRelationId, DependReferenceIndexId, 2, keys,
                         NULL);
    foreach (lc, members) {
      Form_pg_depend member = (Form_pg_depend)GETSTRUCT((HeapTuple)lfirst(lc));

      if (member->deptype == DEPENDENCY_EXTENSION &&
          has_other_owner(member->classid, member->objid))
        ereport(ERROR,
                (errcode(ERRCODE_INSUFFICIENT_PRIVILEGE),
                 errmsg("extension \"%s\" has members that are not a "
                        "superuser's",
                        name),
                 errhint("Their owner can take them out with ALTER EXTENSION "
                         "... DROP.")));
    }
  }
}

/* pg_temp is on a script's path: relations and types there are found by it. */
static void require_no_temporary_objects(void) {
  Oid temp;
  Oid toast;

  GetTempNamespaceState(&temp, &toast);
  if (!OidIsValid(temp)) return;

  if (query("SELECT 1 FROM pg_class WHERE relnamespace = pg_my_temp_schema() "
            "UNION ALL "
            "SELECT 1 FROM pg_type WHERE typnamespace = pg_my_temp_schema() "
            "LIMIT 1",
            NULL) != NIL)
    ereport(ERROR,
            (errcode(ERRCODE_INSUFFICIENT_PRIVILEGE),
             errmsg("the session has temporary objects"),
             errdetail("An extension's script could find them."),
             errhint("Run DISCARD TEMP, or use a new session.")));
}

/*
 * Checks the schema of an installed extension, and any it is moving to or from:
 * each is, or may be, on a script's path.
 */
static void require_safe_extension_schema(const char *name) {
  List     *rows = extension_rows(name);
  ListCell *lc;

  foreach (lc, rows) {
    Oid schema = ((Form_pg_extension)GETSTRUCT((HeapTuple)lfirst(lc)))
                     ->extnamespace;

    require_superusers_schema(schema);
    require_superusers_objects(schema);
  }
}

/* The extensions any version of `name` requires, installed or not. */
static List *required_extensions(const char *name) {
  return query("SELECT DISTINCT unnest(v.requires) "
               "FROM pg_available_extension_versions v WHERE v.name = $1 "
               "ORDER BY 1",
               name);
}

/*
 * The installed extensions `name` requires are what its script relies on: their
 * members are a superuser's, as are their schemas and what those hold.
 */
static void require_safe_dependencies(const char *name) {
  ListCell *lc;

  foreach (lc, required_extensions(name)) {
    const char *required = lfirst(lc);

    require_superusers_members(required);
    require_safe_extension_schema(required);
  }
}

/*
 * Sets lock_timeout for the locks an elevated statement takes before its checks,
 * unless the session waits even less. Returns what end_bounded_wait undoes.
 */
static int begin_bounded_wait(void) {
  int nestlevel = NewGUCNestLevel();

  if (LockTimeout == 0 || LockTimeout > ORIGIN_LOCK_TIMEOUT_MS)
    (void)set_config_option("lock_timeout", ORIGIN_LOCK_TIMEOUT, PGC_USERSET,
                            PGC_S_SESSION, GUC_ACTION_SAVE, true, 0, false);
  return nestlevel;
}

static void end_bounded_wait(int nestlevel) {
  AtEOXact_GUC(true, nestlevel);
}

/* In a PG_CATCH: says what a lock that was not granted in time was for. */
static void rethrow_lock_wait(MemoryContext context) {
  MemoryContextSwitchTo(context);
  if (geterrcode() != ERRCODE_LOCK_NOT_AVAILABLE) PG_RE_THROW();
  FlushErrorState();
  ereport(ERROR,
          (errcode(ERRCODE_LOCK_NOT_AVAILABLE),
           errmsg("could not lock what the extension statement is checked "
                  "against"),
           errdetail("Another transaction holds a lock on a system catalog or "
                     "on an extension of this database."),
           errhint("Try again once that transaction has ended.")));
}

static int compare_names(const ListCell *a, const ListCell *b) {
  return strcmp(lfirst(a), lfirst(b));
}

/*
 * Locks the extensions of `names`, and the object catalogs where the statement
 * runs a script (`script`) or also waits for pg_extension with an extension
 * already locked. Every elevated statement takes these in one order:
 *
 * 1. the installed extensions, by name,
 * 2. the object catalogs,
 * 3. pg_extension, which stands in for one that is not installed.
 *
 * pg_extension is what a statement writes to once it holds its extensions and
 * catalogs, so it comes after them. A statement with no extension locked has
 * nothing to hold the catalogs for: one that is being created is refused without
 * waiting for them.
 */
static void lock_extensions(List *names, bool script) {
  List     *missing = NIL;
  ListCell *lc;

  list_sort(names, compare_names);
  foreach (lc, names) {
    if (OidIsValid(get_extension_oid(lfirst(lc), true)))
      lock_extension(lfirst(lc));
    else
      missing = lappend(missing, lfirst(lc));
  }
  if (script ||
      (missing != NIL && list_length(missing) < list_length(names)))
    lock_object_catalogs();
  foreach (lc, missing)
    lock_extension(lfirst(lc));
}

/*
 * Locks what the checks of an elevated CREATE, UPDATE or SET SCHEMA look at:
 * the extension, if it is installed, those it requires, installed or not, and
 * the catalogs. The extensions come first, as in DROP EXTENSION, which locks one
 * and then writes to the catalogs. Before that, where the statement needs it, the
 * schema of the extensions is made: that waits for a catalog too.
 */
static void lock_for_script(const char *name, bool installed, bool schema) {
  MemoryContext context = CurrentMemoryContext;
  int           nestlevel = begin_bounded_wait();

  PG_TRY();
  {
    List *names;

    if (schema) ensure_schema();
    names = required_extensions(name);
    if (installed) names = lappend(names, pstrdup(name));
    lock_extensions(names, true);
  }
  PG_CATCH();
  {
    rethrow_lock_wait(context);
  }
  PG_END_TRY();
  end_bounded_wait(nestlevel);
}

/*
 * Locks the extensions an elevated DROP EXTENSION names, and returns whether
 * there is any to drop. Where there is none, it takes no lock: the statement is
 * then not to run as the superuser, so that one that appears meanwhile is not
 * dropped unchecked. Where only some are missing, pg_extension is locked for
 * those.
 */
static bool lock_for_drop(const DropStmt *drop, List *names) {
  MemoryContext context = CurrentMemoryContext;
  int           nestlevel;
  bool          installed = false;
  ListCell     *lc;

  foreach (lc, names) {
    if (extension_rows(lfirst(lc)) != NIL)
      installed = true;
    else if (!drop->missing_ok)
      ereport(ERROR, (errcode(ERRCODE_UNDEFINED_OBJECT),
                      errmsg("extension \"%s\" does not exist",
                             (char *)lfirst(lc))));
  }
  if (!installed) return false;

  nestlevel = begin_bounded_wait();
  PG_TRY();
  {
    /* A copy: sorting must not reorder the caller's. */
    lock_extensions(list_copy(names), false);
  }
  PG_CATCH();
  {
    rethrow_lock_wait(context);
  }
  PG_END_TRY();
  end_bounded_wait(nestlevel);
  return true;
}

/*
 * The schema an extension's control file fixes, or NULL. Only pg_catalog is
 * allowed: any other one could be there already, made by the caller.
 */
static const char *fixed_schema(const char *name) {
  List *schemas = query(
      "SELECT DISTINCT v.schema FROM pg_available_extension_versions v "
      "WHERE v.name = $1 AND v.schema IS NOT NULL",
      name);
  ListCell *lc;

  foreach (lc, schemas) {
    if (strcmp((char *)lfirst(lc), "pg_catalog") != 0)
      ereport(ERROR,
              (errcode(ERRCODE_INSUFFICIENT_PRIVILEGE),
               errmsg("only a superuser can create extension \"%s\"", name),
               errdetail("It installs into a schema of its own.")));
  }
  return schemas != NIL ? "pg_catalog" : NULL;
}

static void refuse_schema(const char *name, const char *schema) {
  ereport(ERROR, (errcode(ERRCODE_INSUFFICIENT_PRIVILEGE),
                  errmsg("extension \"%s\" is installed in schema \"%s\"", name,
                         schema),
                  errhint("Leave the SCHEMA clause out.")));
}

/*
 * Pins the schema of CREATE EXTENSION, and returns the statement to run: a copy,
 * where the schema had to be added.
 */
static PlannedStmt *prepare_create(PlannedStmt *pstmt, bool elevate) {
  CreateExtensionStmt *stmt = (CreateExtensionStmt *)pstmt->utilityStmt;
  const char          *fixed;
  const char          *schema;
  bool                 given = false;
  Oid                  namespace;
  ListCell            *lc;

  fixed = fixed_schema(stmt->extname);
  schema = fixed != NULL ? fixed : ORIGIN_SCHEMA;

  foreach (lc, stmt->options) {
    DefElem *option = lfirst_node(DefElem, lc);

    /* It would create, as the superuser, extensions that nothing checked. */
    if (elevate && strcmp(option->defname, "cascade") == 0 &&
        defGetBoolean(option))
      ereport(ERROR,
              (errcode(ERRCODE_INSUFFICIENT_PRIVILEGE),
               errmsg("CREATE EXTENSION ... CASCADE is not allowed for \"%s\"",
                      stmt->extname),
               errhint("Create the extensions it requires first.")));
    if (strcmp(option->defname, "schema") != 0) continue;
    if (strcmp(defGetString(option), schema) != 0)
      refuse_schema(stmt->extname, schema);
    given = true;
  }

  if (elevate) lock_for_script(stmt->extname, false, fixed == NULL);
  namespace = fixed != NULL ? get_namespace_oid(schema, false)
                            : extensions_schema();
  require_superusers_schema(namespace);
  require_superusers_objects(namespace);
  require_safe_dependencies(stmt->extname);
  require_no_temporary_objects();

  if (given || fixed != NULL) return pstmt;

  /* The tree may be a cached one: it is not written to. */
  pstmt = copyObject(pstmt);
  stmt = (CreateExtensionStmt *)pstmt->utilityStmt;
  stmt->options = lappend(
      stmt->options,
      makeDefElem("schema", (Node *)makeString(pstrdup(ORIGIN_SCHEMA)), -1));
  return pstmt;
}

/* The names of the extensions a statement is about; NIL for any other one. */
static List *extension_names(Node *stmt) {
  switch (nodeTag(stmt)) {
  case T_CreateExtensionStmt:
    return list_make1(((CreateExtensionStmt *)stmt)->extname);
  case T_AlterExtensionStmt:
    return list_make1(((AlterExtensionStmt *)stmt)->extname);
  case T_AlterObjectSchemaStmt: {
    AlterObjectSchemaStmt *move = (AlterObjectSchemaStmt *)stmt;

    if (move->objectType != OBJECT_EXTENSION) return NIL;
    return list_make1(strVal(move->object));
  }
  case T_DropStmt: {
    DropStmt *drop = (DropStmt *)stmt;
    List     *names = NIL;
    ListCell *lc;

    if (drop->removeType != OBJECT_EXTENSION) return NIL;
    foreach (lc, drop->objects)
      names = lappend(names, strVal(lfirst(lc)));
    return names;
  }
  case T_CommentStmt: {
    CommentStmt *comment = (CommentStmt *)stmt;

    if (comment->objtype != OBJECT_EXTENSION) return NIL;
    return list_make1(strVal(comment->object));
  }
  default: return NIL;
  }
}

bool origin_handle_extension_stmt(Node *stmt, const utility_hook_args *args,
                                  const char *privileged_role,
                                  const char *privileged_extensions) {
  utility_hook_args run = *args;
  List             *names;
  ListCell         *lc;
  bool              elevate;

  if (!IsTransactionState()) return false;
  names = extension_names(stmt);
  if (names == NIL || superuser()) return false;

  elevate = is_current_role_privileged(privileged_role) &&
            object_ownercheck(DatabaseRelationId, MyDatabaseId, GetUserId()) &&
            privileged_extensions != NULL;
  foreach (lc, names)
    elevate = elevate && is_string_in_comma_delimited_string(
                             (char *)lfirst(lc), privileged_extensions);

  if (IsA(stmt, CreateExtensionStmt)) {
    CreateExtensionStmt *create = (CreateExtensionStmt *)stmt;

    /* Runs nothing: PostgreSQL says that it exists. */
    if (create->if_not_exists &&
        OidIsValid(get_extension_oid(create->extname, true)))
      return false;
    run.pstmt = prepare_create(args->pstmt, elevate);
  } else if (IsA(stmt, AlterExtensionStmt) ||
             IsA(stmt, AlterObjectSchemaStmt)) {
    const char *name = (char *)linitial(names);
    Oid         extension = get_extension_oid(name, true);

    /* PostgreSQL refuses these itself. */
    if (!OidIsValid(extension) ||
        (!elevate && !object_ownercheck(ExtensionRelationId, extension,
                                        GetUserId())))
      return false;

    if (IsA(stmt, AlterObjectSchemaStmt)) {
      Oid target;

      if (strcmp(((AlterObjectSchemaStmt *)stmt)->newschema, ORIGIN_SCHEMA) != 0)
        refuse_schema(name, ORIGIN_SCHEMA);
      if (elevate) lock_for_script(name, true, true);
      target = extensions_schema();
      require_superusers_members(name);
      require_superusers_schema(target);
      require_superusers_objects(target);
      require_safe_dependencies(name);
    } else {
      if (elevate) lock_for_script(name, true, false);
      /* Another session can have dropped it since it was looked up. */
      if (!OidIsValid(get_extension_oid(name, true)))
        ereport(ERROR, (errcode(ERRCODE_UNDEFINED_OBJECT),
                        errmsg("extension \"%s\" does not exist", name)));
      require_superusers_members(name);
      require_safe_extension_schema(name);
      require_safe_dependencies(name);
      require_no_temporary_objects();
    }
  }

  /*
   * CASCADE would drop, as the superuser, what depends on the extension,
   * whoever owns it. Without it the statement drops only the extension.
   */
  if (elevate && IsA(stmt, DropStmt) &&
      ((DropStmt *)stmt)->behavior == DROP_CASCADE)
    ereport(ERROR,
            (errcode(ERRCODE_INSUFFICIENT_PRIVILEGE),
             errmsg("DROP EXTENSION ... CASCADE is not allowed for \"%s\"",
                    (char *)linitial(names)),
             errhint("Drop what depends on it first.")));

  if (elevate && IsA(stmt, DropStmt))
    elevate = lock_for_drop((DropStmt *)stmt, names);

  if (elevate && IsA(stmt, DropStmt)) {
    foreach (lc, names)
      require_superusers_members((char *)lfirst(lc));
  }

  if (elevate)
    RUN_ELEVATED(NULL, run_prev_utility_hook(&run));
  else
    run_prev_utility_hook(&run);
  return true;
}
