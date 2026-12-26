#ifndef ORIGIN_EXTENSIONS_H
#define ORIGIN_EXTENSIONS_H

#include "pg_prelude.h"

/*
 * CREATE, ALTER, ALTER ... SET SCHEMA, DROP and COMMENT ON EXTENSION of a role
 * that is not a superuser. Returns true when the statement was run; false for
 * the hook to carry on with it.
 */
extern bool origin_handle_extension_stmt(Node                    *stmt,
                                         const utility_hook_args *args,
                                         const char *privileged_role,
                                         const char *privileged_extensions);

#endif
