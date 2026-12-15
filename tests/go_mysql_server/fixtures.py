"""SQL fixtures parsed verbatim from upstream go-mysql-server setup data files.

The upstream `enginetest/setup/data/*` files use a small line-oriented format:
a command line (`exec`), followed by one SQL block terminated by a blank line.
Some blocks include a `----` separator and expected output, which is ignored
for setup purposes (all blocks in the vendored data are `exec`).
"""
from __future__ import annotations
import os
import re

HERE = os.path.dirname(os.path.abspath(__file__))
SETUP_DATA_DIR = os.path.join(HERE, "upstream", "enginetest", "setup", "data")

# Mirrors upstream enginetest/setup/helper.go (pinned commit d483d117...).
PROFILES = {
    "mydb": ["mydb"],
    "simple": [
        "mydb", "mytable", "autoincrement", "bigtable", "datetimetable",
        "emptytable", "fk_tbl", "floattable", "newlinetable", "niltable",
        "othertable", "invert_pk", "specialtable", "stringandtable",
        "tabletest", "typestable", "people", "reserved_keywords",
        "pk_tables", "ordinals_ddl", "jsontable", "myhistorytable",
        "keyless", "foo", "graph_tables", "xy",
    ],
    "spatial": ["mydb", "spatial"],
    "json": ["mydb", "jsontable"],
    "fk": ["mydb", "mytable", "fk_tbl", "foo"],
    "infoschema": ["mydb", "mytable", "fk_tbl", "foo"],
    "join": [
        "mydb", "mytable", "pk_tables", "fk_tbl", "othertable", "niltable",
        "xy", "foo", "emptytable",
    ],
    "keyless": ["mydb", "keyless", "keyless_idx", "mytable"],
    "nulls": ["mydb", "null_ranges"],
    "ordinal": ["mydb", "invert_pk", "ordinals_ddl"],
    "complex_index": ["mydb", "pk_tables", "comp_index_tables", "views"],
    "checks": ["mydb", "check_constraint"],
    "pks": ["mydb", "pk_tables"],
    "graph": ["mydb", "graph_tables"],
    "views": ["mydb", "mytable"],
    "showstatus": ["mydb", "mytable", "othertable"],
    "update": [
        "mydb", "mytable", "mytable_del_idx", "floattable", "niltable",
        "typestable", "pk_tables", "othertable", "tabletest",
    ],
    "update_join": [
        "mydb", "mytable", "mytable_del_idx", "othertable", "typestable",
        "pk_tables", "floattable", "niltable", "tabletest",
    ],
    "insert": [
        "mydb", "mytable", "mytable_del_idx", "keyless", "keyless_idx",
        "niltable", "typestable", "emptytable", "autoincrement", "othertable",
        "othertable_del_idx",
    ],
    "blob": ["mydb", "mytable", "blob"],
    "error_simple": [
        "mydb", "mytable", "pk_tables", "myhistorytable", "othertable",
        "specialtable", "datetimetable", "niltable", "foo",
    ],
    "insert_error": ["mydb", "mytable"],
    "delete": ["mydb", "mytable", "tabletest"],
    "delete_error": ["mydb", "mytable", "tabletest", "testdb"],
    "update_error": [
        "mydb", "keyless", "keyless_idx", "people", "pk_tables",
    ],
    "update_ignore": [
        "mydb", "mytable", "mytable_del_idx", "floattable", "niltable",
        "typestable", "pk_tables", "othertable",
    ],
    "verify_privilege": ["mydb", "mytable"],
    "mytable": ["mydb", "mytable"],
    "mytable_foo": ["mydb", "mytable", "foo"],
    "mydb_mytable_pk_fk_other": [
        "mydb", "mytable", "pk_tables", "fk_tbl", "othertable",
    ],
    "sort": ["mydb", "mytable"],
    "views_setup": ["mydb", "views"],
}

# Declaration-specific fixture profile overrides. ScriptTests default to
# `mydb` (the upstream testScriptTests reset harness uses setup.MydbData).
DECLARATION_PROFILES = {
    "ComplexIndexQueries": "complex_index",
    "InfoSchemaQueries": "infoschema",
    "InfoSchemaScripts": "infoschema",
    "SkippedInfoSchemaQueries": "infoschema",
    "SkippedInfoSchemaScripts": "infoschema",
    "SpatialQueryTests": "spatial",
    "SpatialInsertQueries": "spatial",
    "SpatialUpdateTests": "spatial",
    "SpatialDeleteTests": "spatial",
    "SpatialScriptTests": "spatial",
    "SpatialIndexScriptTests": "mydb",
    "SpatialIndexTests": "spatial",
    "JSONTableQueryTests": "mydb",
    "OrdinalDDLQueries": "ordinal",
    "OrdinalDDLWriteQueries": "ordinal",
    "KeylessQueries": "keyless",
    "NullRangeTests": "nulls",
    "JoinQueryTests": "join",
    "JoinScriptTests": "join",
    "JoinsScriptTests": "join",
    "ShowTableStatusQueries": "showstatus",
    "ShowTableStatusScripts": "showstatus",
    "ViewTests": "mytable",
    "VersionedQueries": "mytable",
    "VersionedViewTests": "mytable",
    "VersionedScripts": "mytable",
    "ErrorQueries": "error_simple",
    "BrokenErrorQueries": "error_simple",
    "BrokenQueries": "simple",
    "QueryTests": "simple",
    "FunctionQueryTests": "simple",
    "DateParseQueries": "mydb",
    "InsertQueries": "insert",
    "InsertErrorTests": "mytable",
    "ReplaceQueries": "insert",
    "ReplaceErrorTests": "mytable",
    "UpdateWriteQueryTests": "simple",
    "UpdateScriptTests": "update",
    "UpdateJoinsScriptTests": "update",
    "UpdateJoinScriptTests": "update_join",
    "UpdateIgnoreTests": "update_ignore",
    "UpdateErrorTests": "update_error",
    "GenericUpdateErrorTests": "update",
    "UpdateErrorScripts": "update_error",
    "DeleteTests": "delete",
    "DeleteJoinTests": "delete",
    "DeleteErrorTests": "delete_error",
    "DeleteScriptTests": "delete",
    "InsertErrorScripts": "insert_error",
    "InsertAutoIncrementScripts": "mydb",
    "InsertAutoIncrementErrorScripts": "mydb",
    "InsertIgnoreScripts": "mydb",
    "InsertDuplicateKeyKeyless": "mydb",
    "IgnoreWithDuplicateUniqueKeyKeylessScripts": "mydb",
    "BlobQueries": "blob",
    "BlobWriteQueries": "blob",
    "BlobErrors": "blob",
    "BlobUnsupported": "blob",
    "ChecksOnInsertScripts": "mydb",
    "ChecksOnUpdateScriptTests": "mydb",
    "CreateCheckConstraintsScripts": "checks",
    "DropCheckConstraintsScripts": "mydb",
    "DisallowedCheckConstraintsScripts": "mydb",
    "ColumnAliasQueries": "mytable",
    "RenameColumnScripts": "mydb",
    "ModifyColumnScripts": "mydb",
    "AddColumnScripts": "mydb",
    "DropColumnScripts": "mydb",
    "AlterTableScripts": "mydb",
    "CreateForeignKeyTests": "mydb",
    "DropForeignKeyTests": "mydb",
    "ForeignKeyTests": "mydb",
    "ForeignKeyResolutionTests": "mydb",
    "ForeignKeyTypeTests": "mydb",
    "PreparedScriptTests": "mydb",
    "StatisticsQueries": "mydb",
    "StatsIndexTests": "mydb",
    "StatisticsScriptTests": "mydb",
    "NamedWindowsScriptTests": "mydb",
    "WindowFunctionsScriptTests": "mydb",
    "WindowRangeFramesScriptTests": "mytable",
    "WindowRowFramesScriptTests": "mydb",
    "OnUpdateExprScripts": "mydb",
    "VariablesScriptTests": "mydb",
    "VariableQueries": "mydb",
    "VariableErrorTests": "mydb",
    "ViewScripts": "mydb",
    "ViewCreateInSubroutineTests": "mydb",
    "TriggerTests": "mydb",
    "TriggerErrorTests": "mydb",
    "RollbackTriggerTests": "mydb",
    "ProcedureLogicTests": "mydb",
    "ProcedureCallTests": "mydb",
    "ProcedureDropTests": "mydb",
    "ProcedureShowCreate": "mydb",
    "ProcedureShowStatus": "mydb",
    "ProcedureCreateInSubroutineTests": "mydb",
    "DropDatabaseScriptTests": "mydb",
    "CreateDatabaseScriptTests": "mydb",
    "CreateTableQueries": "mytable_foo",
    "CreateTableScriptTests": "mytable_foo",
    "CreateTableScripts": "mytable_foo",
    "CreateTableInSubroutineTests": "mytable_foo",
    "CreateTableAutoIncrementTests": "mytable_foo",
    "BrokenCreateTableQueries": "mytable",
    "RenameTableScripts": "update",
    "DropColumnKeylessTablesScripts": "tabletest",
    "DeleteErrorTests": "delete_error",
    "DropDatabaseScriptTests": "mydb",
    "DatabaseDefinitionsScriptTests": "mydb",
    "CreateDatabaseScriptTests": "mydb",
}


def parse_setup_file(name: str):
    path = os.path.join(SETUP_DATA_DIR, name)
    lines = open(path, encoding="utf-8", errors="replace").read().splitlines()
    stmts = []
    i = 0
    n = len(lines)
    while i < n:
        line = lines[i].strip()
        i += 1
        if not line or line.startswith("#"):
            continue
        cmd = line.split()[0]
        buf = []
        sep = False
        while i < n:
            raw = lines[i]
            i += 1
            if raw.strip() == "":
                break
            if raw == "----":
                sep = True
                break
            buf.append(raw)
        sql = "\n".join(buf).strip()
        if sep:
            while i < n:
                raw = lines[i]
                i += 1
                if raw.strip() == "":
                    break
        if cmd != "exec":
            # Upstream data files are all exec; keep explicit failure rather than
            # silently skipping a non-setup block.
            raise RuntimeError(f"unsupported setup command {cmd!r} in {name}")
        if sql:
            stmts.append(sql)
    return stmts


_CACHE = {}
try:
    import json as _json
    DECL_SPECS = _json.load(open(os.path.join(HERE, "profiles.json"), encoding="utf-8"))
except Exception:
    DECL_SPECS = {}


def profile_statements(profile: str):
    if profile.startswith("decl:"):
        name = profile[5:]
        spec = DECL_SPECS.get(name)
        if spec is None:
            raise KeyError(f"unknown declaration profile {name!r}")
        files = spec.get("files") or []
        extra = spec.get("sql") or []
        if not files and not extra:
            files = ["mydb"]
        key = f"decl:{name}"
        if key not in _CACHE:
            out = []
            for fname in files:
                out.extend(parse_setup_file(fname))
            out.extend(extra)
            _CACHE[key] = out
        return _CACHE[key]
    if profile.startswith("named:"):
        profile = profile[6:]
    if profile not in PROFILES:
        raise KeyError(f"unknown fixture profile {profile!r}")
    if profile not in _CACHE:
        out = []
        for fname in PROFILES[profile]:
            out.extend(parse_setup_file(fname))
        _CACHE[profile] = out
    return _CACHE[profile]


def profile_for(case, kind_default: str = "simple"):
    decl = case.get("declaration", "")
    if decl in DECL_SPECS:
        return "decl:" + decl
    if case.get("kind") == "script":
        return "named:mydb"
    if decl in DECLARATION_PROFILES:
        return "named:" + DECLARATION_PROFILES[decl]
    return "named:" + kind_default
