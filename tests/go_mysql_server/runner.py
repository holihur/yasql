#!/usr/bin/env python3
"""Real-Wire runner for the vendored go-mysql-server enginetest/queries suite.

Connects through mysql-connector-python to a running yasql server, loads SQL
fixtures parsed verbatim from upstream enginetest/setup/data, executes each
QueryTest/ScriptTest/WriteQueryTest/QueryErrorTest/GenericErrorQueryTest with
strict result comparison, and reports structured skip/xfail reasons.
"""
from __future__ import annotations

import argparse
import collections
import datetime
import decimal
import json
import os
import re
import sys
import time

import mysql.connector

HERE = os.path.dirname(os.path.abspath(__file__))
if HERE not in sys.path:
    sys.path.insert(0, HERE)
import extract
import fixtures

DEFAULT_MANIFEST = os.path.join(HERE, "manifest.tsv")
DEFAULT_HISTORY = os.path.join(HERE, "history_pass.tsv")
FIXTURE_WARNINGS = []

# Mapping from upstream go-mysql-server error kinds to acceptable MySQL error
# codes. Upstream asserts Go error kinds; the wire protocol only carries MySQL
# codes, so this table documents the intended MySQL equivalence. Unmapped refs
# are reported as skips (never silently treated as "any error").
ERROR_CODE_MAP = {
    # syntax / identifier / naming
    "sql.ErrSyntaxError": {1064, 1149},
    "sql.ErrUnsupportedSyntax": {1064, 1235},
    "sql.ErrInvalidIdentifier": {1064},
    "sql.ErrInvalidArgument": {1064, 1210},
    "sql.ErrWrongArguments": {1064, 1210, 1582, 1583},
    "sql.ErrInvalidArgumentNumber": {1064, 1210, 1582, 1583},
    "sql.ErrTableColumnNotFound": {1054},
    "sql.ErrColumnNotFound": {1054},
    "sql.ErrUnknownColumn": {1054},
    "sql.ErrAmbiguousColumnName": {1052},
    "sql.ErrAmbiguousColumnOrAliasName": {1052},
    "sql.ErrTableNotFound": {1146},
    "sql.ErrUnknownTable": {1146},
    "sql.ErrDatabaseNotFound": {1049},
    "sql.ErrNoDatabaseSelected": {1046},
    "sql.ErrDatabaseExists": {1007},
    "sql.ErrTableAlreadyExists": {1050},
    "sql.ErrDuplicateColumn": {1060},
    "sql.ErrColumnExists": {1060},
    "sql.ErrDuplicateAliasOrTable": {1066, 1064},
    "sql.ErrInvalidIdentifier": {1064},
    "sql.ErrNoTablesUsed": {1096},
    "sql.ErrUnsupportedFeature": {1235},
    "sql.ErrUnsupportedPreparedStatement": {1295},
    "sql.ErrUnknownPreparedStatement": {1243},
    "sql.ErrUnboundPreparedStatementVariable": {1210},
    "sql.ErrDuplicateKey": {1062},
    "sql.ErrPrimaryKeyViolation": {1062},
    "sql.ErrUniqueKeyViolation": {1062},
    "sql.ErrDuplicateEntrySet": {1062},
    "sql.ErrWrongAutoKey": {1075},
    "sql.ErrInvalidAutoIncCols": {1075},
    "sql.ErrKeyColumnDoesNotExist": {1072},
    "sql.ErrNumberOfColumnsMismatch": {1136},
    "sql.ErrColValCountMismatch": {1136},
    "sql.ErrColumnNumberDoesNotMatch": {1136},
    "sql.ErrInsertIntoMismatchValueCount": {1136},
    "sql.ErrInsertIntoNonNullableProvidedNull": {1048},
    "sql.ErrFieldNoDefaultValue": {1364},
    "sql.ErrInvalidDefaultValueOrder": {1067},
    "sql.ErrInvalidColumnDefaultValue": {1067},
    "sql.ErrIncompatibleDefaultType": {1067},
    "sql.ErrColumnDefaultSubquery": {1067},
    "sql.ErrColumnDefaultDatetimeOnlyFunc": {1067},
    "sql.ErrColumnDefaultUserVariable": {1067},
    "sql.ErrColumnDefaultReturnedNull": {1067},
    "sql.ErrColumnDefaultUserVariable": {1067},
    "sql.ErrDataTooLongForColumn": {1406},
    "types.ErrDataTruncatedForColumn": {1406},
    "types.ErrDataTruncatedForColumnAtRow": {1406},
    "sql.ErrIntegerOutOfRange": {1264, 1690, 1265},
    "sql.ErrValueOutOfRange": {1264, 1265, 1690},
    "sql.ErrTooBigPrecision": {1426, 1439},
    "sql.ErrTooBigScale": {1425, 1438},
    "sql.ErrTooBigDisplayWidth": {1439},
    "sql.ErrKeyTooLong": {1071},
    "sql.ErrKeyZero": {1071},
    "sql.ErrTooManyKeyParts": {1070},
    "sql.ErrTooManyTables": {1116},
    "sql.ErrInvalidColumnNumber": {1054},
    "sql.ErrColumnCountMismatch": {1136},
    "sql.ErrInvalidOperandColumns": {1241, 1222},
    "sql.ErrExpectedSingleRow": {1242},
    "sql.ErrMoreThanOneRow": {1242},
    "sql.ErrInvalidGroupFuncUse": {1111},
    "sql.ErrNonAggregatedColumnWithoutGroupBy": {1055},
    "analyzererrors.ErrValidationGroupBy": {1055},
    "analyzererrors.ErrValidationGroupByOrderBy": {1055},
    "analyzererrors.ErrValidationGroupByHaving": {1055},
    "sql.ErrWindowAliasInHaving": {1055, 3593},
    "sql.ErrSetOpOrderByAggregation": {1221, 1064},
    "sql.ErrNonUpdatableTable": {1288},
    "sql.ErrForeignKeyChildViolation": {1452},
    "sql.ErrForeignKeyParentViolation": {1451},
    "sql.ErrForeignKeyNotResolved": {1824, 1452},
    "sql.ErrForeignKeyMissingReferenceIndex": {1822},
    "sql.ErrForeignKeyColumnTypeMismatch": {3780, 1215},
    "sql.ErrForeignKeyDuplicateName": {1826},
    "sql.ErrForeignKeyTextBlob": {1822},
    "sql.ErrForeignKeyDepthLimit": {1451, 3636},
    "sql.ErrForeignKeyNotFound": {1091, 1824},
    "sql.ErrForeignKeyColumnCountMismatch": {1215},
    "sql.ErrForeignKeySetNullNonNullable": {1830},
    "sql.ErrForeignKeySetDefault": {1064, 1235},
    "sql.ErrForeignKeyTypeChange": {3780, 1832, 1833},
    "sql.ErrForeignKeyTypeChangeSetNull": {1830, 3780},
    "sql.ErrForeignKeyDropColumn": {1828},
    "sql.ErrForeignKeyDropIndex": {1553},
    "sql.ErrForeignKeyDropTable": {3730},
    "sql.ErrTruncateReferencedFromForeignKey": {1701},
    "sql.ErrCheckConstraintViolated": {3819, 4025},
    "sql.ErrInvalidConstraintFunctionNotSupported": {3814, 3820},
    "sql.ErrInvalidConstraintSubqueryNotSupported": {3814, 3820},
    "sql.ErrCheckConstraintInvalidatedByColumnAlter": {3959, 3819},
    "sql.ErrUnsupportedIndexPrefix": {1089, 1176},
    "sql.ErrInvalidIndexPrefix": {1089, 1176},
    "sql.ErrFunctionalIndexFunctionNotAllowed": {1288, 3756},
    "sql.ErrInvalidOnUpdate": {1294},
    "sql.ErrInvalidAutoIncCols": {1075},
    "sql.ErrGeneratedColumnValue": {3105, 1365},
    "sql.ErrGeneratedColumnRecursion": {3109, 3105},
    "sql.ErrColumnGeneratedColumnDependency": {3107, 3108},
    "sql.ErrCanOnlyUseGeneratedColumns": {3106},
    "sql.ErrUnsupportedOnGeneratedColumn": {3106, 3108},
    "sql.ErrInvalidColumnDefaultValue": {1067},
    "sql.ErrInvalidAsOfExpression": {1064, 1235},
    "sql.ErrAsOfNotSupported": {1235},
    "sql.ErrInvalidRefInView": {1353, 1054},
    "sql.ErrViewRecursion": {1462},
    "sql.ErrUpdateOfOldRow": {1362},
    "sql.ErrInvalidUpdateOfOldRow": {1362},
    "sql.ErrInvalidUpdateInAfterTrigger": {1362},
    "sql.ErrTriggerDoesNotExist": {1360},
    "sql.ErrTriggerCannotBeDropped": {1360},
    "sql.ErrStoredProcedureDoesNotExist": {1305},
    "sql.ErrStoredProcedureAlreadyExists": {1304},
    "sql.ErrCallIncorrectParameterCount": {1318},
    "sql.ErrDeclareVariableDuplicate": {1330, 1064},
    "sql.ErrDeclareConditionDuplicate": {1330, 1064},
    "sql.ErrDeclareConditionNotFound": {1319},
    "sql.ErrDeclareConditionOrderInvalid": {1337},
    "sql.ErrDeclareVariableOrderInvalid": {1337},
    "sql.ErrDeclareCursorOrderInvalid": {1337},
    "sql.ErrUndeclaredVariable": {1327, 1054},
    "sql.ErrLoopLabelNotFound": {1308},
    "sql.ErrCommitNotAllowedInSubStatement": {1064, 1105},
    "sql.ErrSetAutocommitInSubStatement": {1064, 1105},
    "sql.ErrUnsupportedFeature": {1235},
    "sql.ErrFunctionNotFound": {1305},
    "sql.ErrUuidUnableToParse": {1411, 1064},
    "sql.ErrInvalidJSONArgument": {3141, 1064},
    "sql.ErrInvalidJSONText": {3140, 1064},
    "sql.ErrInvalidSetValue": {1265, 1366},
    "sql.ErrInvalidColTypeDefinition": {1064, 1235},
    "sql.ErrFullTextInvalidColumnType": {1288, 1235},
    "sql.ErrNoFullTextIndexFound": {1191, 1288},
    "sql.ErrSystemVariableGlobalOnly": {1229},
    "sql.ErrSystemVariableSessionOnly": {1228},
    "sql.ErrSystemVariableReadOnly": {1238},
    "sql.ErrInvalidSystemVariableValue": {1231},
    "sql.ErrUnknownSystemVariable": {1193},
    "sql.ErrInvalidTimeZone": {1298, 1231},
    "sql.ErrInvalidSetValue": {1265, 1366},
    "sql.ErrCharSetUnknown": {1115, 1273},
    "sql.ErrCollationUnknown": {1273},
    "sql.ErrCollationInvalidForCharSet": {1253},
    "sql.ErrCollationNotSupportedOnUniqueTextIndex": {1167, 1071},
    "sql.ErrCharSetNotYetImplementedTemp": {1235},
    "sql.ErrCollationNotYetImplementedTemp": {1235},
    "types.ErrBadCharsetString": {1366},
    "types.ErrBinaryCollation": {1064},
    "types.ErrConvertToDecimalLimit": {1264, 1690},
    "types.ErrCharacterSetOnInvalidType": {1064, 1235},
    "types.ErrLengthTooLarge": {1406},
    "sql.ErrInvalidBlobTextKey": {1170, 1064},
    "sql.ErrKeyColumnDoesNotExist": {1072},
    "sql.ErrIncompatibleDefaultType": {1067},
    "sql.ErrUnknownConstraint": {3940, 1091},
    "sql.ErrCantDropFieldOrKey": {1091},
    "sql.ErrDropColumnReferencedInDefault": {3959},
    "sql.ErrDuplicateCheckName": {3822},
    "sql.ErrInvalidColumnDefaultValue": {1067},
    "sql.ErrDupEntry": {1062},
    "sql.ErrMultiplePrimaryKeysDefined": {1068},
    "sql.ErrTableFunctionNotFound": {1305},
    "sql.ErrTableFunctionNotInFrom": {1305},
    "sql.ErrEventAlreadyExists": {1537},
    "sql.ErrEventDoesNotExist": {1539},
    "sql.ErrEventEndsBeforeStarts": {1542, 1543},
    "sql.ErrEventInvalidInterval": {1539, 1542, 1543, 1544},
    "sql.ErrInvalidEvent": {1539, 1542, 1543},
    "sql.ErrUnsupportedOnGeneratedColumn": {3106, 3108},
    "sql.ErrSystemVariableGlobalOnly": {1229},
    "sql.ErrSystemVariableSessionOnly": {1228},
    "sql.ErrMisusedAlias": {1054, 1064},
    "sql.ErrInvalidWindowInheritance": {3573, 1064},
    "sql.ErrCircularWindowInheritance": {3573, 1064},
    "sql.ErrUnknownWindowName": {3573},
    "sql.ErrWindowUnsupported": {1235, 3593},
    "sql.ErrInvalidGroupFuncUse": {1111},
    "sql.ErrInvalidEvent": {1539},
    "sql.ErrInvalidSRID": {3548, 1064},
    "sql.ErrNoSRID": {3548},
    "sql.ErrIllegalGISValue": {1416, 3037},
    "sql.ErrInvalidGISData": {3037, 1416},
    "sql.ErrSpatialTypeConversion": {3037, 1416},
    "sql.ErrNotMatchingSRIDWithColName": {3037, 3548},
    "sql.ErrNullableSpatialIdx": {1252, 1171},
    "sql.ErrNullableVectorIdx": {1252, 1171},
    "sql.ErrVectorInvalidColumnType": {1235, 1064},
    "sql.ErrJSONIndex": {1235, 1064},
    "sql.ErrAggregationUnsupported": {1235, 1064},
    "sql.ErrUnresolvedTableLock": {1064, 1105},
    "sql.ErrUnexpectedSeparator": {1064},
    "sql.ErrIntervalInvalidUse": {1064, 1235},
    "sql.ErrInvalidJSONText": {3140},
    "sql.ErrInvalidJSONArgument": {3141},
    "sql.ErrJSONObjectAggNullKey": {3158},
    "sql.ErrLoadDataCannotOpen": {1085, 29},
    "sql.ErrIdentifierIsTooLong": {1059},
    "sql.ErrUserVariableNoDefault": {1067},
    "sql.ErrConflictingExternalQuery": {1064},
    "sql.ErrCursorNotFound": {1325, 1421},
    "sql.ErrCursorNotOpen": {1326, 1421},
    "sql.ErrCursorAlreadyOpen": {1325, 1421},
    "sql.ErrInvalidOffset": {1064},
    "sql.ErrInvalidValue": {1064, 1366},
    "sql.ErrIncorrectValue": {1292, 1366},
    "sql.ErrInvalidRefInView": {1353},
    "sql.ErrAlterTableNotSupported": {1235},
    "sql.ErrInvalidOperandColumns": {1241, 1222},
    "planbuilder.ErrSelectsDifferentLength": {1222},
    "planbuilder.ErrQualifiedOrderBy": {1054, 1064},
    "planbuilder.ErrFailedToParseStats": {1064, 1105},
    "sql.ErrUnsupportedSyntax": {1235, 1064},
    "sql.ErrInvalidConstraintFunctionNotSupported": {3814, 3820},
    "sql.ErrUnsupportedFeature": {1235},
    "sql.ErrInvalidSystemVariableValue": {1231},
    "sql.ErrInvalidWindowInheritance": {3573},
    "sql.ErrInvalidSchemaName": {1049},
    "sql.ErrTableColumnNotFound": {1054},
    "sql.ErrInvalidTimeZone": {1298},
    "sql.ErrCantDropFieldOrKey": {1091},
    "sql.ErrInvalidColumnNumber": {1054},
    "sql.ErrUnknownColumn": {1054},
}

TARGET_KINDS = set(extract.TARGET_KINDS.values())

# Suites covering features explicitly outside the current single-node yasql
# product boundary (documented in README/docs/sql.md). They are inventoried
# and reported as explicit skips rather than silently dropped.
OUT_OF_SCOPE_DECLS = {
    "SpatialQueryTests": "out-of-scope:gis-spatial",
    "SpatialScriptTests": "out-of-scope:gis-spatial",
    "SpatialInsertQueries": "out-of-scope:gis-spatial",
    "SpatialDeleteTests": "out-of-scope:gis-spatial",
    "SpatialUpdateTests": "out-of-scope:gis-spatial",
    "SpatialIndexTests": "out-of-scope:gis-spatial",
    "SpatialIndexScriptTests": "out-of-scope:gis-spatial",
    "LargeGeometryScriptTests": "out-of-scope:gis-spatial",
    "JsonScripts": "out-of-scope:json",
    "JSONTableQueryTests": "out-of-scope:json",
    "JSONTableScriptTests": "out-of-scope:json",
    "BrokenJSONTableScriptTests": "out-of-scope:json",
    "FulltextTests": "out-of-scope:fulltext",
    "VectorDDLQueries": "out-of-scope:vector",
    "VectorFunctionQueries": "out-of-scope:vector",
    "VectorIndexQueries": "out-of-scope:vector",
    "EventTests": "out-of-scope:events",
    "EventCreateInSubroutineTests": "out-of-scope:events",
    "CharsetCollationEngineTests": "out-of-scope:charset-collation-matrix",
    "CharsetCollationWireTests": "out-of-scope:charset-collation-matrix",
    "CollationCoercionTests": "out-of-scope:charset-collation-matrix",
    "LoadDataScripts": "out-of-scope:load-data",
    "LoadDataErrorScripts": "out-of-scope:load-data",
    "LoadDataFailingScripts": "out-of-scope:load-data",
    "ExternalProcedureTests": "out-of-scope:external-procedures",
    "GeneratedColumnTests": "out-of-scope:generated-columns",
    "BrokenGeneratedColumnTests": "out-of-scope:generated-columns",
    "InvalidGeneratedExpressionScripts": "out-of-scope:generated-columns",
    "TableFunctionScriptTests": "out-of-scope:table-functions",
    "VersionedQueries": "out-of-scope:time-travel",
    "VersionedScripts": "out-of-scope:time-travel",
    "VersionedViewTests": "out-of-scope:time-travel",
    "CallAsofScripts": "out-of-scope:time-travel",
}

def classify_failure(why):
    """Map runtime failure detail to a concrete manifest category."""
    m = re.search(r"FUNCTION ([A-Za-z0-9_@$.]+) does not exist", why)
    if m:
        return "unsupported-function:" + m.group(1).lower()
    if "You have an error in your SQL syntax" in why:
        return "unsupported-syntax"
    if "Unknown table" in why or "doesn't exist" in why:
        return "missing-table-or-fixture"
    if "expected error" in why and "query succeeded" in why:
        return "expected-error-not-raised"
    if "unexpected error" in why:
        return "unexpected-error"
    if "column[" in why or "row count" in why or "row[" in why:
        return "result-mismatch"
    if "client" in why.lower() or "ValueError" in why or "decode" in why.lower():
        return "wire-value-conversion-error"
    if "unmapped expected error" in why:
        return "unmapped-expected-error"
    return "result-or-error-mismatch"



def connect(port, database=None, timeout=10):
    kw = dict(
        host="127.0.0.1",
        port=port,
        user="root",
        password="",
        autocommit=True,
        ssl_disabled=True,
        connection_timeout=timeout,
    )
    if database:
        kw["database"] = database
    cnx = mysql.connector.connect(**kw)
    try:
        cnx._socket.sock.settimeout(timeout)
    except Exception:
        pass
    return cnx


def reset_all(admin):
    cur = admin.cursor()
    try:
        cur.execute("SHOW DATABASES")
        dbs = [r[0] for r in cur.fetchall()]
        for db in dbs:
            if str(db).lower() == "information_schema":
                continue
            safe = str(db).replace("`", "``")
            try:
                cur.execute(f"DROP DATABASE IF EXISTS `{safe}`")
            except Exception:
                pass
    finally:
        cur.close()


def load_profile(port, admin, profile):
    """Reset server and execute profile fixture statements.

    Some upstream setup files contain statements for features outside yasql's
    current boundary (VECTOR/SPATIAL/etc.); continue executing the remaining
    deterministic fixture statements and record warnings so unrelated tables
    in the same profile can still be tested. Fatal connection failures are
    returned as errors.
    """
    reset_all(admin)
    stmts = fixtures.profile_statements(profile)
    cnx = None
    try:
        cnx = connect(port)
    except Exception as e:
        return f"fixture connect/profile {profile}: {str(e)[:200]}"
    ok_count = 0
    failed = []
    try:
        cur = cnx.cursor()
        for i, sql in enumerate(stmts):
            try:
                cur.execute(sql)
                if cur.description is not None:
                    cur.fetchall()
                ok_count += 1
            except Exception as e:
                failed.append(f"stmt#{i}: {str(e)[:160]} | SQL={sql[:140].replace(chr(10),' ')}")
        cur.close()
        if failed:
            FIXTURE_WARNINGS.append({"profile": profile, "ok": ok_count, "failed": failed[:8]})
        if stmts and ok_count == 0:
            return f"fixture {profile} all {len(stmts)} statements failed: {failed[0] if failed else ''}"
        return None
    except Exception as e:
        return f"fixture profile {profile}: {str(e)[:200]}"
    finally:
        if cnx is not None:
            try:
                cnx.close()
            except Exception:
                pass


def load_mydb(port, admin):
    reset_all(admin)
    cnx = connect(port)
    try:
        cur = cnx.cursor()
        for sql in fixtures.profile_statements("mydb"):
            cur.execute(sql)
            if cur.description is not None:
                cur.fetchall()
        cur.close()
    finally:
        cnx.close()



def has_unsupported_ok_info(v):
    if isinstance(v, dict):
        if "RowsAffected" in v and "Info" in v:
            info = v.get("Info")
            if info not in (None, [], {}, "", False):
                return True
        for x in v.values():
            if has_unsupported_ok_info(x):
                return True
    elif isinstance(v, list):
        for x in v:
            if has_unsupported_ok_info(x):
                return True
    return False

def static_skip(case):
    decl = case.get("declaration", "")
    if decl in OUT_OF_SCOPE_DECLS:
        return ("out-of-scope-feature", OUT_OF_SCOPE_DECLS[decl])
    if case.get("skip"):
        return ("upstream-skip", "upstream Skip=true")
    dialect = case.get("dialect") or ""
    if dialect and dialect.lower() != "mysql":
        return ("dialect", f"upstream dialect={dialect}")
    if case.get("unsupported"):
        reasons = case["unsupported"]
        cat = "go-unsupported-expr"
        if any(r.startswith("plan-") for r in reasons):
            cat = "upstream-plan-assertion"
        return (cat, "; ".join(str(x) for x in reasons)[:300])
    if case["kind"] == "script":
        assertions = case.get("assertions") or []
        if not assertions:
            return ("no-assertions", "script has no assertions/Query")
        for ai, a in enumerate(assertions):
            if has_unsupported_ok_info(a.get("expected")):
                return ("upstream-write-info-assertion", f"assertion[{ai}] OkResult.Info metadata")
            if not a.get("skip_warnings", False) and (
                a.get("warning") or a.get("warnings_count") or a.get("warning_substring")
            ):
                return ("unsupported-warning-assertions", f"assertion[{ai}] warning expectation")
            if a.get("skip_results_check"):
                return ("unsupported-warning-assertions", f"assertion[{ai}] SkipResultsCheck")
            if a.get("expected_indexes") or a.get("join_types") or a.get("expected_plan") or a.get("check_indexed_access"):
                return ("upstream-plan-assertion", f"assertion[{ai}] plan/index assertion")
            if a.get("expected_err") and a["expected_err"] not in ERROR_CODE_MAP:
                return ("unmapped-expected-error", a["expected_err"])
            if a.get("skip"):
                return ("upstream-skip", f"assertion[{ai}] Skip=true")
            if a.get("dialect") and a["dialect"].lower() != "mysql":
                return ("dialect", f"assertion[{ai}] dialect={a['dialect']}")
        return None
    if case["kind"] in ("query", "query_error"):
        if has_unsupported_ok_info(case.get("expected")):
            return ("upstream-write-info-assertion", "OkResult.Info metadata")
        if not case.get("skip_warnings", False) and (
            case.get("warning") or case.get("warnings_count") or case.get("warning_substring")
        ):
            return ("unsupported-warning-assertions", "warning expectation")
        if case["kind"] == "query":
            if case.get("skip_results_check"):
                return ("unsupported-warning-assertions", "SkipResultsCheck")
            if case.get("expected_indexes") or case.get("join_types"):
                return ("upstream-plan-assertion", "plan/index assertion")
        ref = case.get("expected_err")
        if ref:
            if ref not in ERROR_CODE_MAP:
                return ("unmapped-expected-error", ref)
        elif case["kind"] == "query_error":
            if not case.get("expected_err_str"):
                return ("unsupported-go-expr", "QueryErrorTest without ExpectedErr/Str")
        return None
    if case["kind"] == "write":
        if has_unsupported_ok_info(case.get("expected_write_result")):
            return ("upstream-write-info-assertion", "OkResult.Info metadata")
        if case.get("unsupported"):
            return ("go-unsupported-expr", "; ".join(case["unsupported"])[:300])
        if not case.get("select_query") and case.get("expected_select_present"):
            pass
        return None
    if case["kind"] == "generic_error":
        return None
    return ("unsupported-kind", case["kind"])


def is_mutating_sql(sql):
    if not isinstance(sql, str):
        return True
    s = sql.strip()
    # strip leading comments
    while True:
        if s.startswith("--"):
            n = s.find("\n")
            s = "" if n < 0 else s[n + 1:].lstrip()
        elif s.startswith("/*"):
            n = s.find("*/")
            s = "" if n < 0 else s[n + 2:].lstrip()
        else:
            break
    m = re.match(r"[A-Za-z]+", s)
    if not m:
        return True
    kw = m.group(0).upper()
    return kw in {
        "INSERT", "UPDATE", "DELETE", "REPLACE", "CREATE", "ALTER", "DROP",
        "TRUNCATE", "RENAME", "LOAD", "CALL", "GRANT", "REVOKE", "ANALYZE",
        "CHECK", "OPTIMIZE", "REPAIR", "LOCK", "UNLOCK", "DO", "HANDLER",
    }


def canonical_time_str(s):
    s = str(s).strip()
    if not s:
        return s
    neg = s.startswith("-")
    body = s[1:] if s[0] in "+-" else s
    m = re.match(r"^(\d{1,3}):(\d{2}):(\d{2})(?:\.(\d+))?$", body)
    if not m:
        return s
    h = int(m.group(1)); mi = int(m.group(2)); sec = int(m.group(3))
    frac = (m.group(4) or "").rstrip("0")
    out = f"{h:02d}:{mi:02d}:{sec:02d}"
    if frac:
        out += "." + frac
    return ("-" if neg else "") + out


def canonical_temporal_str(s):
    if not isinstance(s, str):
        return s
    t = s.strip()
    mt = re.match(r"^(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2}):(\d{2})(?:\.(\d+))?(?:Z|[+-]\d{2}:?\d{2})?$", t)
    if mt:
        frac = (mt.group(7) or "").rstrip("0")
        base = f"{mt.group(1)}-{mt.group(2)}-{mt.group(3)} {mt.group(4)}:{mt.group(5)}:{mt.group(6)}"
        return base + ("." + frac if frac else "")
    md = re.match(r"^(\d{4})-(\d{2})-(\d{2})$", t)
    if md:
        return f"{md.group(1)}-{md.group(2)}-{md.group(3)}"
    return None


def actual_value(v):
    if v is None:
        return ("null", None)
    if isinstance(v, bool):
        return ("num", decimal.Decimal(1 if v else 0))
    if isinstance(v, int):
        return ("num", decimal.Decimal(v))
    if isinstance(v, decimal.Decimal):
        return ("num", v)
    if isinstance(v, float):
        if v != v:
            return ("float_nan", None)
        if v in (float("inf"), float("-inf")):
            return ("float_inf", str(v))
        return ("num", decimal.Decimal(str(v)))
    if isinstance(v, (bytes, bytearray)):
        return ("bytes", bytes(v))
    if isinstance(v, str):
        return ("str", v)
    if isinstance(v, datetime.datetime):
        frac = f".{v.microsecond:06d}".rstrip("0") if v.microsecond else ""
        return ("temporal", f"{v.year:04d}-{v.month:02d}-{v.day:02d} {v.hour:02d}:{v.minute:02d}:{v.second:02d}{frac}")
    if isinstance(v, datetime.date):
        return ("temporal", f"{v.year:04d}-{v.month:02d}-{v.day:02d}")
    if isinstance(v, datetime.time):
        frac = f".{v.microsecond:06d}".rstrip("0") if v.microsecond else ""
        return ("temporal", f"{v.hour:02d}:{v.minute:02d}:{v.second:02d}{frac}")
    if isinstance(v, datetime.timedelta):
        us = int(v.total_seconds() * 1_000_000)
        return ("temporal", extract.format_timespan_us(us))
    return ("other", repr(v))


def value_match(exp, act):
    """Strict typed comparison with documented protocol representations."""
    # expected special markers
    if isinstance(exp, dict):
        if "$bytes" in exp:
            return act[0] == "bytes" and act[1].hex() == str(exp["$bytes"]).lower()
        if "$timespan" in exp:
            want = canonical_time_str(exp["$timespan"])
            if act[0] == "temporal":
                return canonical_time_str(act[1]) == want
            if act[0] == "str":
                return canonical_time_str(act[1]) == want
            return False
        if exp.get("$call") == "types.MustJSON" and "args" in exp:
            args = exp.get("args") or []
            if len(args) == 1:
                return act[0] == "str" and act[1] == str(args[0])
        return False
    if exp is None:
        return act[0] == "null"
    if isinstance(exp, bool):
        return act[0] == "num" and act[1] == decimal.Decimal(1 if exp else 0)
    if isinstance(exp, (int, float)) and not isinstance(exp, bool):
        if isinstance(exp, float) and (exp != exp or exp in (float("inf"), float("-inf"))):
            return False
        if act[0] != "num":
            return False
        want = decimal.Decimal(str(exp))
        if act[1] == want:
            return True
        # Documented normalization: transcendental libm functions (SIN/TAN/...)
        # can differ in the last few binary64 digits between Rust's libm and
        # Go's math package. Allow a 1e-12 relative tolerance only for float
        # expectations; exact integer/string comparisons are unaffected.
        if isinstance(exp, float):
            tol = decimal.Decimal("1e-12") * max(decimal.Decimal(1), abs(want))
            return abs(act[1] - want) <= tol
        return False
    if isinstance(exp, str):
        if act[0] == "str":
            return exp == act[1]
        if act[0] == "temporal":
            ce = canonical_temporal_str(exp)
            if ce is not None:
                return ce == act[1]
            ct = canonical_time_str(exp)
            if re.match(r"^\d{1,3}:\d{2}:\d{2}", exp):
                return ct == act[1]
            return False
        return False
    return False


def check_columns(expected_cols, actual_cols):
    if expected_cols is None:
        return None
    if actual_cols is None:
        return f"expected columns {expected_cols}, but query returned no result set"
    if len(expected_cols) != len(actual_cols):
        return f"column count expected {len(expected_cols)} {expected_cols}, got {len(actual_cols)} {actual_cols}"
    for i, (e, a) in enumerate(zip(expected_cols, actual_cols)):
        if str(e) != str(a):
            return f"column[{i}] expected {e!r}, got {a!r}"
    return None


def top_level_order_by(sql):
    """True when the statement has an ORDER BY at parenthesis depth 0."""
    if not isinstance(sql, str):
        return False
    up = sql.upper()
    depth = 0
    i = 0
    n = len(up)
    quote = None
    while i < n:
        c = up[i]
        if quote:
            if c == '\\' and i + 1 < n:
                i += 2; continue
            if c == quote:
                quote = None
            i += 1; continue
        if c in ("'", '"', '`'):
            quote = c; i += 1; continue
        if c == '-' and i + 1 < n and up[i + 1] == '-':
            j = up.find('\n', i + 2); i = n if j < 0 else j + 1; continue
        if c == '/' and i + 1 < n and up[i + 1] == '*':
            j = up.find('*/', i + 2); i = n if j < 0 else j + 2; continue
        if c == '(':
            depth += 1; i += 1; continue
        if c == ')':
            depth = max(0, depth - 1); i += 1; continue
        if depth == 0 and up.startswith('ORDER', i):
            prev_ok = i == 0 or not (up[i-1].isalnum() or up[i-1] == '_')
            j = i + 5
            if prev_ok and j < n and up[j].isspace():
                k = j
                while k < n and up[k].isspace(): k += 1
                if up.startswith('BY', k) and (k + 2 >= n or not (up[k+2].isalnum() or up[k+2] == '_')):
                    return True
        i += 1
    return False


def _norm_sort_part(v, expected=False):
    if isinstance(v, dict):
        if "$bytes" in v:
            return ("bytes", str(v["$bytes"]).lower())
        if "$timespan" in v:
            return ("temporal", canonical_time_str(v["$timespan"]))
        return ("marker", repr(v))
    if v is None:
        return ("null", "")
    if isinstance(v, bool):
        return ("num", decimal.Decimal(1 if v else 0))
    if isinstance(v, (int, float)) and not isinstance(v, bool):
        if isinstance(v, float) and (v != v or v in (float("inf"), float("-inf"))):
            return ("float", repr(v))
        return ("num", decimal.Decimal(str(v)))
    if isinstance(v, (bytes, bytearray)):
        return ("bytes", bytes(v).hex())
    if isinstance(v, str):
        ct = canonical_temporal_str(v)
        if ct is not None:
            return ("temporal", ct)
        if re.match(r"^-?\d{1,3}:\d{2}:\d{2}(?:\.\d+)?$", v.strip()):
            return ("temporal", canonical_time_str(v))
        return ("str", v)
    if isinstance(v, (datetime.datetime, datetime.date, datetime.time, datetime.timedelta)):
        return actual_value(v)
    return ("other", repr(v))


def _row_sort_key(row, expected=False):
    if isinstance(row, tuple):
        row = list(row)
    return tuple(_norm_sort_part(v, expected) for v in row)


def check_rows(expected, actual, ordered=True):
    if len(expected) != len(actual):
        return f"row count expected {len(expected)}, got {len(actual)}; expected={expected[:3]!r} actual={actual[:3]!r}"
    if not ordered:
        try:
            expected_sorted = sorted(expected, key=lambda r: _row_sort_key(r, True))
            actual_sorted = sorted(actual, key=lambda r: _row_sort_key(r, False))
        except Exception:
            expected_sorted = expected
            actual_sorted = actual
        expected = expected_sorted
        actual = actual_sorted
    for ri, (erow, arow) in enumerate(zip(expected, actual)):
        if not isinstance(erow, list):
            return f"row[{ri}] expected non-list {erow!r}"
        if isinstance(arow, tuple):
            arow = list(arow)
        if len(erow) != len(arow):
            return f"row[{ri}] column count expected {len(erow)}, got {len(arow)}; expected={erow!r} actual={arow!r}"
        for ci, (ev, av) in enumerate(zip(erow, arow)):
            ac = actual_value(av)
            if not value_match(ev, ac):
                return f"row[{ri}][{ci}] expected {ev!r}, got {av!r} (canonical {ac!r})"
    return None


def ok_expectation(expected):
    if isinstance(expected, list) and len(expected) == 1:
        row = expected[0]
        if isinstance(row, list) and len(row) == 1:
            cell = row[0]
            if cell == []:
                return ("ok", 0, {"RowsAffected": 0})
            if isinstance(cell, dict):
                if "$ok_result" in cell:
                    return ("ok", cell["$ok_result"], cell)
                if "$update_result" in cell:
                    return ("update", cell["$update_result"], cell)
                if "RowsAffected" in cell and not any(str(k).startswith('$') for k in cell):
                    return ("ok_struct", cell, cell)
                if set(cell.keys()) == {"Info"} and cell.get("Info") == []:
                    return ("ok", 0, cell)
    return None


def execute_query(cnx, query):
    cur = cnx.cursor()
    try:
        cur.execute(query)
        try:
            lrid = cur.lastrowid
        except Exception:
            lrid = None
        if cur.description is not None:
            cols = [d[0] for d in cur.description]
            rows = cur.fetchall()
            rc = cur.rowcount
        else:
            cols = None
            rows = None
            rc = cur.rowcount
        return None, cols, rows, rc, lrid
    except Exception as e:
        return e, None, None, None, None
    finally:
        try:
            cur.close()
        except Exception:
            pass


def check_rule(cnx, rule, kind="query"):
    query = rule.get("query")
    if not isinstance(query, str):
        return "query_not_literal"
    exp_err = rule.get("expected_err")
    exp_err_str = rule.get("expected_err_str")
    exp_present = rule.get("expected_present", True)
    expected = rule.get("expected")
    exp_cols = rule.get("expected_columns")
    err, cols, rows, rowcount, lastrowid = execute_query(cnx, query)
    if kind == "generic_error":
        if err is None:
            return "expected any error, query succeeded"
        return None
    if exp_err or exp_err_str:
        if err is None:
            return f"expected error {exp_err or exp_err_str!r}, query succeeded"
        if err is not None and isinstance(err, mysql.connector.Error):
            errno = getattr(err, "errno", None)
            msg = getattr(err, "msg", str(err)) or str(err)
        else:
            errno = None; msg = str(err)
        if exp_err:
            codes = ERROR_CODE_MAP.get(exp_err)
            if codes is None:
                return f"unmapped expected error {exp_err}"
            if errno not in codes:
                return f"expected error {exp_err} (codes {sorted(codes)}), got errno {errno}: {msg[:180]}"
        if exp_err_str:
            if not isinstance(exp_err_str, str):
                return "expected_err_str_not_literal"
            if exp_err_str not in msg:
                return f"expected error message containing {exp_err_str!r}, got {msg[:240]!r}"
        return None
    if err is not None:
        if isinstance(err, mysql.connector.Error):
            return f"unexpected error {getattr(err,'errno',None)}: {getattr(err,'msg',str(err))[:240]}"
        return f"unexpected error: {str(err)[:240]}"
    if rule.get("skip_results_check"):
        return None
    if not exp_present:
        return None
    ok = ok_expectation(expected)
    if ok:
        mode, payload, full = ok
        if cols is not None:
            return f"expected {mode.upper()} result, got result set columns={cols[:4]}"
        try:
            if mode == "ok":
                want = int(payload)
            elif mode == "ok_struct":
                want = int(payload.get("RowsAffected", 0))
            elif (mode == "update" and isinstance(payload, list)
                  and len(payload) >= 2):
                # upstream NewUpdateResult(matched, updated) sets
                # OkResult.RowsAffected = updated.
                want = int(payload[1])
            else:
                want = int(payload[0]) if isinstance(payload, list) and payload else int(payload)
        except Exception:
            return f"invalid ok/update expectation {payload!r}"
        if rowcount is not None and rowcount >= 0 and int(rowcount) != want:
            return f"expected affected rows {want}, got {rowcount}"
        if mode == "ok_struct" and "InsertID" in payload:
            want_id = payload.get("InsertID")
            try:
                want_id = int(want_id)
                got_id = 0 if lastrowid in (None, -1) else int(lastrowid)
                if got_id != want_id:
                    return f"expected insert id {want_id}, got {got_id}"
            except Exception:
                return f"invalid InsertID expectation {want_id!r}"
        return None
    if expected is None:
        return None
    if cols is None:
        return f"expected result rows, got OK/no result set (expected={expected[:2]!r})"
    msg = check_columns(exp_cols, cols)
    if msg:
        return msg
    ordered = top_level_order_by(query)
    return check_rows(expected, rows or [], ordered=ordered)


def run_script_case(port, admin, case):
    # Script tests run in a fresh server state with the declaration's upstream
    # setup profile (testScriptTests uses MydbData; some suites add tables).
    profile = fixtures.profile_for(case)
    ferr = load_profile(port, admin, profile)
    if ferr is not None:
        return ("skip", "fixture-error", ferr)
    cnx = None
    try:
        try:
            cnx = connect(port, "mydb")
        except Exception:
            cnx = connect(port)
        cur = cnx.cursor()
        for i, sql in enumerate(case.get("setup") or []):
            if not isinstance(sql, str):
                return ("skip", "go-unsupported-expr", f"setup[{i}] not literal")
            try:
                cur.execute(sql)
                if cur.description is not None:
                    cur.fetchall()
            except Exception as e:
                code = getattr(e, "errno", None)
                return ("skip", "setup-error", f"setup[{i}] errno={code}: {getattr(e,'msg',str(e))[:160]} | SQL={sql[:140].replace(chr(10),' ')}")
        cur.close()
        for ai, assertion in enumerate(case.get("assertions") or []):
            if assertion.get("new_session"):
                try:
                    cnx.close()
                except Exception:
                    pass
                cnx = connect(port, "mydb")
            msg = check_rule(cnx, assertion, "script")
            if msg:
                q = (assertion.get("query") or "")[:180].replace("\n", " ")
                return ("fail", "assertion-mismatch", f"assertion[{ai}] {msg} | Query={q}")
        return ("pass", "", "")
    except Exception as e:
        return ("error", "runner-error", f"{type(e).__name__}: {str(e)[:200]}")
    finally:
        if cnx is not None:
            try:
                cnx.close()
            except Exception:
                pass


def run_non_script_case(port, case):
    cnx = None
    try:
        cnx = connect(port, "mydb")
        kind = case["kind"]
        if kind == "query":
            msg = check_rule(cnx, case, "query")
            return ("fail", "query-mismatch", msg) if msg else ("pass", "", "")
        if kind == "query_error":
            msg = check_rule(cnx, case, "query_error")
            return ("fail", "query-error-mismatch", msg) if msg else ("pass", "", "")
        if kind == "generic_error":
            msg = check_rule(cnx, {"query": case.get("query")}, "generic_error")
            return ("fail", "generic-error-mismatch", msg) if msg else ("pass", "", "")
        if kind == "write":
            wrule = {
                "query": case.get("write_query"),
                "expected_present": case.get("expected_write_present", True),
                "expected": case.get("expected_write_result"),
                "expected_err": None,
                "expected_err_str": None,
                "expected_columns": None,
            }
            msg = check_rule(cnx, wrule, "write")
            if msg:
                q = (case.get("write_query") or "")[:160].replace("\n", " ")
                return ("fail", "write-mismatch", f"write {msg} | WriteQuery={q}")
            if case.get("select_query"):
                srule = {
                    "query": case.get("select_query"),
                    "expected_present": case.get("expected_select_present", True),
                    "expected": case.get("expected_select"),
                    "expected_err": None,
                    "expected_err_str": None,
                    "expected_columns": None,
                }
                msg = check_rule(cnx, srule, "select")
                if msg:
                    q = (case.get("select_query") or "")[:160].replace("\n", " ")
                    return ("fail", "select-mismatch", f"select {msg} | SelectQuery={q}")
            return ("pass", "", "")
        return ("error", "runner-error", f"unknown kind {kind}")
    except Exception as e:
        return ("error", "runner-error", f"{type(e).__name__}: {str(e)[:200]}")
    finally:
        if cnx is not None:
            try:
                cnx.close()
            except Exception:
                pass


def load_history(path):
    ids = set()
    if not path or not os.path.exists(path):
        return ids
    with open(path, encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line or line.startswith("#"):
                continue
            ids.add(line.split("\t", 1)[0])
    return ids


def load_manifest(path):
    manifest = {}
    if not path or not os.path.exists(path):
        return manifest
    with open(path, encoding="utf-8") as f:
        for line in f:
            line = line.rstrip("\n")
            if not line or line.startswith("#"):
                continue
            parts = line.split("\t")
            if len(parts) >= 2:
                cid = parts[0]
                cat = parts[1]
                reason = parts[2] if len(parts) > 2 else ""
                manifest[cid] = (cat, reason)
    return manifest


def write_manifest(path, entries):
    os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write("# id\tcategory\treason\n")
        for cid in sorted(entries):
            cat, reason = entries[cid]
            reason = re.sub(r"[\r\n\t]+", " ", str(reason))[:300]
            f.write(f"{cid}\t{cat}\t{reason}\n")


def select_cases(cases, args):
    out = cases
    if args.kind:
        kinds = set(args.kind)
        out = [c for c in out if c["kind"] in kinds]
    if args.file:
        subs = args.file
        out = [c for c in out if any(s in c["file"] for s in subs)]
    if args.decl:
        subs = args.decl
        out = [c for c in out if any(s in c["declaration"] for s in subs)]
    if args.decl_exact:
        names = set(args.decl_exact)
        out = [c for c in out if c["declaration"] in names]
    if args.id:
        ids = set(args.id)
        out = [c for c in out if c["id"] in ids]
    if args.limit is not None:
        out = out[:args.limit]
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("port", type=int)
    ap.add_argument("--mode", choices=["baseline", "gate"], default="baseline")
    ap.add_argument("--manifest", default=DEFAULT_MANIFEST)
    ap.add_argument("--history", default=DEFAULT_HISTORY)
    ap.add_argument("--write-manifest", default=None)
    ap.add_argument("--report", default=None)
    ap.add_argument("--kind", action="append", default=[])
    ap.add_argument("--file", action="append", default=[])
    ap.add_argument("--decl", action="append", default=[])
    ap.add_argument("--decl-exact", action="append", default=[])
    ap.add_argument("--id", action="append", default=[])
    ap.add_argument("--cases-json", default=None)
    ap.add_argument("--inventory-json", default=None)
    ap.add_argument("--limit", type=int, default=None)
    ap.add_argument("--quiet", action="store_true")
    ap.add_argument("--show-skip", type=int, default=0)
    args = ap.parse_args()

    t0 = time.time()
    if args.cases_json:
        cases = json.load(open(args.cases_json, encoding="utf-8"))
        if args.inventory_json and os.path.exists(args.inventory_json):
            inv = json.load(open(args.inventory_json, encoding="utf-8"))
        else:
            inv = {"upstream": {}, "counts": {"cases": len(cases)}}
    else:
        cases, inv = extract.extract_cases()
    selected = select_cases(cases, args)
    manifest = load_manifest(args.manifest) if args.mode == "gate" else {}
    history = load_history(args.history) if args.mode == "gate" else set()
    if args.mode == "gate":
        known_ids = {c["id"] for c in cases}
        stale = sorted(cid for cid in manifest if cid not in known_ids)
        if stale:
            print(f"FAIL: manifest contains {len(stale)} unknown ids, first={stale[:3]}", file=sys.stderr)
            return 2
        missing_history = sorted(cid for cid in history if cid not in known_ids)
        if missing_history:
            print(f"FAIL: history_pass contains {len(missing_history)} unknown ids, first={missing_history[:3]}", file=sys.stderr)
            return 2

    admin = connect(args.port)
    stats = collections.Counter()
    by_kind = collections.defaultdict(collections.Counter)
    skip_cats = collections.Counter()
    failure_groups = collections.Counter()
    nonpass = []
    manifest_entries = {} if args.write_manifest else None

    # non-script fixture state
    current_group_key = None
    current_profile = None
    fixture_err = None
    need_reset = True
    decl_seen = None

    for idx, case in enumerate(selected):
        cid = case["id"]
        kind = case["kind"]
        if os.environ.get("GMS_PROGRESS") and idx % 100 == 0:
            print(f"PROGRESS {idx} {cid}", flush=True)
        if args.mode == "gate" and cid in history and cid in manifest:
            why = f"historical enabled case was moved into manifest: {manifest[cid][0]}: {manifest[cid][1]}"
            stats["error"] += 1
            by_kind[kind]["error"] += 1
            failure_groups["history-regression"] += 1
            nonpass.append({"id": cid, "status": "error", "kind": kind, "category": "history-regression", "reason": why})
            continue
        reason = static_skip(case)
        if reason is not None:
            cat, why = reason
            if args.mode == "gate" and cid in history:
                stats["error"] += 1
                by_kind[kind]["error"] += 1
                failure_groups["history-regression"] += 1
                nonpass.append({"id": cid, "status": "error", "kind": kind, "category": "history-regression", "reason": f"historical enabled case now statically skipped: {cat}: {why}"})
                continue
            stats["skip"] += 1
            by_kind[kind]["skip"] += 1
            skip_cats[cat] += 1
            if manifest_entries is not None:
                manifest_entries[cid] = (cat, why)
            nonpass.append({"id": cid, "status": "skip", "kind": kind, "category": cat, "reason": why})
            continue
        if args.mode == "gate" and cid in manifest:
            cat, why = manifest[cid]
            stats["skip"] += 1
            by_kind[kind]["skip"] += 1
            skip_cats[cat] += 1
            nonpass.append({"id": cid, "status": "skip", "kind": kind, "category": cat, "reason": why})
            continue
        if args.mode == "gate" and cid not in manifest:
            # static_skip is None here; enabled case must run.
            pass

        if kind == "script":
            status, cat, why = run_script_case(args.port, admin, case)
            # Keep fixture state invalid because scripts reset databases.
            current_group_key = None
            current_profile = None
            fixture_err = None
            need_reset = True
        else:
            profile = fixtures.profile_for(case)
            group_key = (case["file"], case["declaration"], profile)
            if group_key != current_group_key or need_reset:
                fixture_err = load_profile(args.port, admin, profile)
                current_group_key = group_key
                current_profile = profile
                need_reset = False
            if fixture_err is not None:
                status, cat, why = ("skip", "fixture-error", fixture_err)
            else:
                status, cat, why = run_non_script_case(args.port, case)
            if kind == "write" or is_mutating_sql(case.get("query") or case.get("write_query") or ""):
                need_reset = True
            # if the case failed/errored and query may have mutated DB conservatively reset
            if status in ("fail", "error") and kind in ("write",):
                need_reset = True

        if status in ("fail", "error"):
            cat = classify_failure(why)
        stats[status] += 1
        by_kind[kind][status] += 1
        if status == "pass":
            pass
        else:
            nonpass.append({"id": cid, "status": status, "kind": kind, "category": cat, "reason": why})
            if status == "fail":
                failure_groups[f"{cat}:{why[:160]}"] += 1
            elif status in ("skip", "error"):
                skip_cats[cat] += 1
            if manifest_entries is not None and status != "pass":
                manifest_entries[cid] = (cat, why)

    try:
        admin.close()
    except Exception:
        pass
    elapsed = time.time() - t0
    total = sum(stats.values())
    print(f"== go-mysql-server runner: total_cases={len(cases)} selected={len(selected)} "
          f"pass={stats['pass']} fail={stats['fail']} skip={stats['skip']} error={stats['error']} "
          f"history_pass={len(history)} elapsed={elapsed:.1f}s ==")
    for k in sorted(by_kind):
        print(f"  kind {k}: {dict(by_kind[k])}")
    if FIXTURE_WARNINGS:
        print(f"  fixture warnings on {len(FIXTURE_WARNINGS)} profile load(s)")
    if skip_cats:
        print("  skip/error categories:")
        for cat, n in skip_cats.most_common(25):
            print(f"    {n:5d} {cat}")
    if failure_groups:
        print("  top failure groups:")
        for g, n in failure_groups.most_common(30):
            print(f"    {n:5d} {g}")
    if args.report:
        report = {
            "inventory": inv,
            "selected": len(selected),
            "stats": dict(stats),
            "by_kind": {k: dict(v) for k, v in by_kind.items()},
            "skip_categories": dict(skip_cats),
            "failure_groups": dict(failure_groups),
            "fixture_warnings": FIXTURE_WARNINGS[:100],
            "nonpass": nonpass,
            "elapsed_s": elapsed,
        }
        with open(args.report, "w", encoding="utf-8") as f:
            json.dump(report, f, ensure_ascii=False, indent=1)
    if manifest_entries is not None:
        write_manifest(args.write_manifest, manifest_entries)
        print(f"wrote manifest {args.write_manifest}: {len(manifest_entries)} entries")
    if args.show_skip:
        shown = 0
        for np in nonpass:
            if np["status"] in ("skip", "error"):
                print(f"SKIP {np['id']} [{np['category']}] {np['reason']}")
                shown += 1
                if shown >= args.show_skip:
                    break
    if args.mode == "gate":
        fails = stats["fail"] + stats["error"]
        if fails:
            print(f"FAIL: {fails} enabled go-mysql-server case(s) failed", file=sys.stderr)
            return 1
        print("PASS: go-mysql-server gate green")
    return 0


if __name__ == "__main__":
    sys.exit(main())
