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
 * until its transaction ends (lock_extension, lock_object_catalogs), and it
 * creates no extension but the one it names.
 */
#include "origin_extensions.h"

#include <access/htup_details.h>
#include <access/xact.h>
#include <catalog/namespace.h>
#include <catalog/pg_class.h>
#include <catalog/pg_collation.h>
#include <catalog/pg_conversion.h>
#include <catalog/pg_database.h>
#include <catalog/pg_extension.h>
#include <catalog/pg_namespace.h>
#include <catalog/pg_opclass.h>
#include <catalog/pg_operator.h>
#include <catalog/pg_opfamily.h>
#include <catalog/pg_proc.h>
#include <catalog/pg_statistic_ext.h>
#include <catalog/pg_ts_config.h>
#include <catalog/pg_ts_dict.h>
#include <catalog/pg_type.h>
#include <commands/defrem.h>
#include <commands/extension.h>
#include <executor/spi.h>
#include <nodes/makefuncs.h>
#include <storage/lmgr.h>
#include <utils/builtins.h>
#include <utils/guc.h>
#include <utils/snapmgr.h>
#include <utils/syscache.h>

#include "utils.h"

/* The schema the extensions are installed in. */
#define ORIGIN_SCHEMA "extensions"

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

/*
 * Keeps others from creating, changing or moving an object of any kind that
 * require_superusers_objects looks at, or a schema, until the transaction ends.
 * No lock on a schema does that: creating a function, say, takes none. The mode
 * conflicts with itself, so that of two statements that run scripts one waits
 * for the other, rather than both deadlocking on the catalogs their scripts
 * write.
 */
static void lock_object_catalogs(void) {
  static const Oid catalogs[] = {
      NamespaceRelationId,      RelationRelationId,
      TypeRelationId,           ProcedureRelationId,
      OperatorRelationId,       OperatorFamilyRelationId,
      OperatorClassRelationId,  CollationRelationId,
      ConversionRelationId,     TSConfigRelationId,
      TSDictionaryRelationId,   StatisticExtRelationId,
  };

  for (size_t i = 0; i < lengthof(catalogs); i++)
    LockRelationOid(catalogs[i], ShareRowExclusiveLock);
}

/*
 * Keeps ALTER EXTENSION ... ADD and DROP, which take the same lock, off the
 * extension until the transaction ends. Where there is none, none is created
 * until then either: the statement must not come upon one that was not checked.
 */
static void lock_extension(const char *name) {
  for (;;) {
    Oid extension = get_extension_oid(name, true);

    if (!OidIsValid(extension)) {
      LockRelationOid(ExtensionRelationId, ShareRowExclusiveLock);
      if (!OidIsValid(get_extension_oid(name, true))) return;
      continue;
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

/* Refuses a schema that anyone but a superuser owns or can create in. */
static void require_superusers_schema(Oid schema) {
  HeapTuple tuple = SearchSysCache1(NAMESPACEOID, ObjectIdGetDatum(schema));
  Datum     datum;
  bool      isnull;
  bool      safe;

  if (!HeapTupleIsValid(tuple)) elog(ERROR, "schema %u does not exist", schema);
  safe = superuser_arg(((Form_pg_namespace)GETSTRUCT(tuple))->nspowner);

  datum = SysCacheGetAttr(NAMESPACEOID, tuple, Anum_pg_namespace_nspacl,
                          &isnull);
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
  ReleaseSysCache(tuple);

  if (!safe)
    ereport(ERROR,
            (errcode(ERRCODE_INSUFFICIENT_PRIVILEGE),
             errmsg("schema \"%s\" is not the superuser's alone",
                    get_namespace_name(schema)),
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
  if (query("SELECT 1 FROM ("
            "SELECT relnamespace, relowner FROM pg_class "
            "UNION ALL SELECT pronamespace, proowner FROM pg_proc "
            "UNION ALL SELECT typnamespace, typowner FROM pg_type "
            "UNION ALL SELECT oprnamespace, oprowner FROM pg_operator "
            "UNION ALL SELECT opcnamespace, opcowner FROM pg_opclass "
            "UNION ALL SELECT opfnamespace, opfowner FROM pg_opfamily "
            "UNION ALL SELECT collnamespace, collowner FROM pg_collation "
            "UNION ALL SELECT connamespace, conowner FROM pg_conversion "
            "UNION ALL SELECT cfgnamespace, cfgowner FROM pg_ts_config "
            "UNION ALL SELECT dictnamespace, dictowner FROM pg_ts_dict "
            "UNION ALL SELECT stxnamespace, stxowner FROM pg_statistic_ext"
            ") AS o (namespace, owner) "
            "JOIN pg_roles r ON r.oid = o.owner "
            "WHERE o.namespace = $1::oid AND NOT r.rolsuper LIMIT 1",
            psprintf("%u", schema)) != NIL)
    ereport(ERROR,
            (errcode(ERRCODE_INSUFFICIENT_PRIVILEGE),
             errmsg("schema \"%s\" holds objects that are not a superuser's",
                    get_namespace_name(schema)),
             errdetail("An extension's script could find them."),
             errhint("Move them to another schema, or drop them.")));
}

/*
 * Refuses an extension with a member that is not a superuser's. pg_shdepend
 * names the owner of every object but the bootstrap superuser's.
 */
static void require_superusers_members(const char *name) {
  if (query("SELECT 1 FROM pg_extension e "
            "JOIN pg_depend d ON d.refclassid = 'pg_extension'::regclass "
            "AND d.refobjid = e.oid AND d.deptype = 'e' "
            "JOIN pg_shdepend s ON s.classid = d.classid "
            "AND s.objid = d.objid AND s.deptype = 'o' "
            "AND s.dbid = (SELECT oid FROM pg_database "
            "WHERE datname = current_database()) "
            "JOIN pg_roles r ON r.oid = s.refobjid "
            "WHERE e.extname = $1 AND NOT r.rolsuper LIMIT 1",
            name) != NIL)
    ereport(ERROR,
            (errcode(ERRCODE_INSUFFICIENT_PRIVILEGE),
             errmsg("extension \"%s\" has members that are not a superuser's",
                    name),
             errhint("Their owner can take them out with ALTER EXTENSION ... "
                     "DROP.")));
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

/* The schemas of the installed extensions any version of `name` requires. */
static void require_safe_dependencies(const char *name) {
  List *schemas = query(
      "SELECT e.extnamespace FROM pg_extension e WHERE e.extname IN "
      "(SELECT unnest(v.requires) FROM pg_available_extension_versions v "
      "WHERE v.name = $1)",
      name);
  ListCell *lc;

  foreach (lc, schemas) {
    Oid schema = atooid((char *)lfirst(lc));

    require_superusers_schema(schema);
    require_superusers_objects(schema);
  }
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

  if (fixed == NULL && elevate) ensure_schema();
  namespace = get_namespace_oid(schema, false);
  if (elevate) lock_object_catalogs();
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
      if (elevate) ensure_schema();
      target = get_namespace_oid(ORIGIN_SCHEMA, false);
      if (elevate) {
        lock_extension(name);
        lock_object_catalogs();
      }
      require_superusers_members(name);
      require_superusers_schema(target);
      require_superusers_objects(target);
      require_safe_dependencies(name);
    } else {
      List *schema;
      Oid   current;

      if (elevate) {
        lock_extension(name);
        lock_object_catalogs();
      }
      schema = query("SELECT extnamespace FROM pg_extension WHERE extname = $1",
                     name);

      /* Another session can have dropped it since it was looked up. */
      if (schema == NIL)
        ereport(ERROR, (errcode(ERRCODE_UNDEFINED_OBJECT),
                        errmsg("extension \"%s\" does not exist", name)));
      current = atooid((char *)linitial(schema));
      require_superusers_members(name);
      require_superusers_schema(current);
      require_superusers_objects(current);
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

  if (elevate && IsA(stmt, DropStmt)) {
    foreach (lc, names)
      lock_extension((char *)lfirst(lc));
    foreach (lc, names)
      require_superusers_members((char *)lfirst(lc));
  }

  if (elevate)
    RUN_ELEVATED(NULL, run_prev_utility_hook(&run));
  else
    run_prev_utility_hook(&run);
  return true;
}
