//! Linter, autocompletado y división en sentencias para SQL (PostgreSQL, MySQL, SQLite), Redis
//! y MongoDB (órdenes del shell en .mongodb / .mongodb.js).
//!
//! Port a Rust de `AsistenteSql`/`Textos` de SQLQuest (© 2026 Florat Estudios · Brayan Garcias,
//! PolyForm Noncommercial 1.0.0), con el esquema real de la conexión abierta. Es prudente a
//! propósito: sólo marca como error lo que el motor también rechazará con seguridad.
//! La guía de comandos (guia-comandos.json) sale de los catálogos del mismo proyecto.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Dialect {
    #[default]
    Postgres,
    MySql,
    Sqlite,
    Redis,
    Mongo,
}

impl Dialect {
    pub fn from_kind(k: &str) -> Self {
        match k {
            "mysql" => Dialect::MySql,
            "sqlite" => Dialect::Sqlite,
            "redis" => Dialect::Redis,
            "mongo" => Dialect::Mongo,
            _ => Dialect::Postgres,
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            Dialect::Postgres => "postgres",
            Dialect::MySql => "mysql",
            Dialect::Sqlite => "sqlite",
            Dialect::Redis => "redis",
            Dialect::Mongo => "mongo",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Col {
    pub name: String,
    pub ty: String,
    pub pk: bool,
    pub fk: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Table {
    #[allow(dead_code)]
    pub schema: String,
    pub name: String,
    pub cols: Vec<Col>,
    pub rows: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Schema {
    pub dialect: Dialect,
    pub tables: Vec<Table>,
    /// Redis: clave → tipo.
    pub keys: HashMap<String, String>,
    /// Hay conexión (si no, el dialecto se adivina y no se comprueban tablas).
    pub live: bool,
}

thread_local! {
    static SCHEMA: RefCell<Schema> = RefCell::new(Schema::default());
}

pub fn set_schema(s: Schema) {
    SCHEMA.with(|x| *x.borrow_mut() = s);
}

pub fn dialect() -> Dialect {
    SCHEMA.with(|s| s.borrow().dialect)
}

/// ¿El editor debe usar este asistente para la ruta?
pub fn handles(path: &str) -> bool {
    let p = path.to_lowercase();
    p.ends_with(".sql") || p.ends_with(".psql") || p.ends_with(".mysql") || p.ends_with(".sqlite") || p.ends_with(".redis") || is_mongo_file(&p)
}

/// Scripts de MongoDB: .mongodb y .mongodb.js (como los «playgrounds» de VS Code).
pub fn is_mongo_file(path: &str) -> bool {
    let p = path.to_lowercase();
    p.ends_with(".mongodb") || p.ends_with(".mongodb.js")
}

/// Dialecto de un archivo: el de la conexión abierta, salvo que la extensión diga otra cosa.
pub fn dialect_for(path: &str) -> Dialect {
    let p = path.to_lowercase();
    if p.ends_with(".redis") {
        return Dialect::Redis;
    }
    if is_mongo_file(&p) {
        return Dialect::Mongo;
    }
    let d = dialect();
    if d == Dialect::Redis || d == Dialect::Mongo {
        return Dialect::Postgres;
    }
    d
}

// ---------------------------------------------------------------- guía de comandos

#[derive(Clone, Debug)]
pub struct Card {
    pub name: String,
    pub group: String,
    pub syntax: String,
    pub desc: String,
    pub example: String,
    pub caution: String,
    // Redis
    pub key_type: String,
    pub min: i64,
    pub max: i64,
    #[allow(dead_code)]
    pub writes: bool,
}

pub struct Guide {
    pub groups_sql: Vec<String>,
    pub groups_redis: Vec<String>,
    pub groups_mongo: Vec<String>,
    pub cards: HashMap<&'static str, Vec<Card>>,
}

pub fn guide() -> &'static Guide {
    static G: OnceLock<Guide> = OnceLock::new();
    G.get_or_init(|| {
        let v: Value = serde_json::from_str(include_str!("guia-comandos.json")).unwrap_or_default();
        let strs = |a: &Value| a.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect::<Vec<_>>();
        let card = |c: &Value| Card {
            name: c["n"].as_str().unwrap_or("").into(),
            group: c["g"].as_str().unwrap_or("").into(),
            syntax: c["s"].as_str().unwrap_or("").into(),
            desc: c["d"].as_str().unwrap_or("").into(),
            example: c["e"].as_str().unwrap_or("").into(),
            caution: c["c"].as_str().unwrap_or("").into(),
            key_type: c["t"].as_str().unwrap_or("").into(),
            min: c["min"].as_i64().unwrap_or(0),
            max: c["max"].as_i64().unwrap_or(-1),
            writes: c["w"].as_bool().unwrap_or(false),
        };
        let mut cards = HashMap::new();
        for k in ["postgres", "mysql", "sqlite"] {
            cards.insert(k, v["sql"][k].as_array().into_iter().flatten().map(card).collect());
        }
        cards.insert("redis", v["redis"].as_array().into_iter().flatten().map(card).collect());
        cards.insert("mongo", mongo_cards());
        let groups_mongo = ["Consultar", "Operadores", "Agregación", "Escribir", "Índices", "Administración"].map(String::from).to_vec();
        Guide { groups_sql: strs(&v["grupos_sql"]), groups_redis: strs(&v["grupos_redis"]), groups_mongo, cards }
    })
}

pub fn cards(d: Dialect) -> &'static [Card] {
    guide().cards.get(d.key()).map(|v| v.as_slice()).unwrap_or(&[])
}

fn card_for(d: Dialect, word: &str) -> Option<&'static Card> {
    cards(d).iter().find(|c| c.name.eq_ignore_ascii_case(word))
}

// ---------------------------------------------------------------- vocabulario

fn set(words: &'static str) -> HashSet<&'static str> {
    words.split_whitespace().collect()
}

struct Vocab {
    palabras: HashSet<&'static str>,
    funciones: HashSet<&'static str>,
    inicios: HashSet<&'static str>,
    fragmentos: HashSet<&'static str>,
    tipos: HashSet<&'static str>,
    sistema: HashSet<&'static str>,
}

const CLAUSULAS: &[&str] = &[
    "SELECT", "FROM", "WHERE", "GROUP", "ORDER", "HAVING", "LIMIT", "JOIN", "INNER", "LEFT", "RIGHT", "OUTER", "VALUES", "INTO", "SET", "UPDATE", "DELETE",
    "INSERT", "DISTINCT", "BETWEEN", "OFFSET", "UNION", "RETURNING", "TABLE", "PRIMARY", "FOREIGN", "REFERENCES", "DEFAULT", "UNIQUE", "CONSTRAINT", "INDEX",
    "NULL", "CASCADE", "CREATE", "DROP", "ALTER", "BEGIN", "COMMIT", "ROLLBACK", "WHEN", "THEN", "ELSE", "CASE", "EXISTS", "LIKE", "INTEGER", "VARCHAR",
    "BOOLEAN", "TIMESTAMP", "NOT", "AND",
];

const SUGERENCIAS: &[&str] = &[
    "SELECT", "FROM", "WHERE", "ORDER BY", "GROUP BY", "HAVING", "LIMIT", "INNER JOIN", "LEFT JOIN", "RIGHT JOIN", "JOIN", "ON", "AND", "OR", "NOT", "IN",
    "IS NULL", "IS NOT NULL", "LIKE", "BETWEEN", "DISTINCT", "AS", "ASC", "DESC", "INSERT INTO", "VALUES", "UPDATE", "SET", "DELETE FROM", "RETURNING",
    "CREATE TABLE", "CREATE INDEX", "CREATE VIEW", "DROP TABLE", "ALTER TABLE", "ADD COLUMN", "PRIMARY KEY", "FOREIGN KEY", "REFERENCES", "NOT NULL",
    "DEFAULT", "UNIQUE", "CHECK", "CONSTRAINT", "CASCADE", "BEGIN", "COMMIT", "ROLLBACK", "SAVEPOINT", "CASE", "WHEN", "THEN", "ELSE", "END", "EXISTS",
    "UNION", "UNION ALL", "WITH", "OVER", "PARTITION BY", "OFFSET", "INTEGER", "TEXT", "VARCHAR", "BOOLEAN", "NUMERIC", "DECIMAL", "TIMESTAMP", "DATE",
    "SERIAL", "AUTOINCREMENT", "AUTO_INCREMENT", "EXPLAIN", "TRUNCATE", "GRANT", "REVOKE", "TRANSACTION",
];

fn vocab() -> &'static Vocab {
    static V: OnceLock<Vocab> = OnceLock::new();
    V.get_or_init(|| Vocab {
        palabras: set("SELECT FROM WHERE AND OR NOT IN IS NULL LIKE ILIKE BETWEEN EXISTS AS ON USING JOIN INNER LEFT RIGHT FULL OUTER CROSS NATURAL GROUP BY ORDER ASC DESC HAVING LIMIT OFFSET FETCH FIRST NEXT ROWS ROW ONLY DISTINCT ALL ANY SOME UNION INTERSECT EXCEPT INSERT INTO VALUES UPDATE SET DELETE RETURNING CREATE TABLE VIEW INDEX UNIQUE PRIMARY KEY FOREIGN REFERENCES DEFAULT CHECK CONSTRAINT DROP ALTER ADD COLUMN RENAME TO IF CASCADE RESTRICT TRUNCATE BEGIN COMMIT ROLLBACK SAVEPOINT RELEASE TRANSACTION START WORK CASE WHEN THEN ELSE END WITH RECURSIVE OVER PARTITION WINDOW FILTER GRANT REVOKE ROLE USER SCHEMA DATABASE TRIGGER FUNCTION PROCEDURE RETURNS RETURN LANGUAGE DECLARE EXECUTE FOR EACH BEFORE AFTER INSTEAD OF NEW OLD AUTOINCREMENT AUTO_INCREMENT SERIAL BIGSERIAL INTEGER INT BIGINT SMALLINT TEXT VARCHAR CHAR BOOLEAN BOOL REAL NUMERIC DECIMAL FLOAT DOUBLE PRECISION DATE TIME TIMESTAMP TIMESTAMPTZ INTERVAL JSON JSONB BLOB BYTEA UUID ENUM TRUE FALSE COLLATE EXPLAIN ANALYZE VACUUM PRAGMA SHOW DESCRIBE USE REPLACE IGNORE CONFLICT DO NOTHING DUPLICATE LATERAL TEMP TEMPORARY MATERIALIZED REFRESH CALL COPY LOCK NOWAIT SKIP LOCKED SHARE ISOLATION LEVEL READ WRITE COMMITTED UNCOMMITTED REPEATABLE SERIALIZABLE ENGINE CHARSET CHARACTER GENERATED ALWAYS STORED VIRTUAL IDENTITY UNSIGNED ZEROFILL COMMENT POLICY ENABLE DISABLE SECURITY OWNER PUBLIC PRIVILEGES IDENTIFIED PASSWORD EVENT SCHEDULE EVERY AT DELIMITER LOOP WHILE REPEAT UNTIL LEAVE ITERATE ELSEIF ELSIF OPEN CLOSE CURSOR HANDLER CONTINUE EXIT SIGNAL SQLSTATE PERFORM RAISE NOTICE EXCEPTION STRICT VOLATILE STABLE IMMUTABLE SETOF VARIADIC OUT INOUT DEFINER INVOKER TABLESPACE EXTENSION SEQUENCE NULLS LAST ESCAPE SIMILAR ARRAY WITHIN ORDINALITY PARTITIONED RANGE LIST HASH MODULUS REMAINDER INHERIT CONCURRENTLY INCLUDE BTREE GIN GIST BRIN FULLTEXT SPATIAL STRAIGHT_JOIN FORCE LOW_PRIORITY HIGH_PRIORITY QUICK WITHOUT ZONE LOCAL GLOBAL SESSION VALUE DATA MATCH SIMPLE PARTIAL DEFERRABLE INITIALLY DEFERRED IMMEDIATE EXCLUDE TABLES DATABASES SCHEMAS COLUMNS FIELDS INDEXES KEYS STATUS VARIABLES PROCESSLIST GRANTS WARNINGS ERRORS ENGINES PLUGINS TRIGGERS EVENTS PROFILES PROFILE MASTER REPLICA REPLICAS SLAVE BINARY LOGS BINLOG PROCEDURES FUNCTIONS COLLATION EXTENDED STORAGE INNODB MYISAM MEMORY ROW_FORMAT COMPRESSED DYNAMIC ALGORITHM INPLACE INSTANT SHARED EXCLUSIVE NONE VISIBLE INVISIBLE NAMES AUTOCOMMIT PERSIST CONSISTENT SNAPSHOT CHAIN QUERY CONNECTION OPTION ADMIN USAGE FILE PROCESS RELOAD SHUTDOWN SUPER ROUTINE REQUIRE SSL ACCOUNT UNLOCK FLUSH HOSTS OPTIMIZE REPAIR DIV XOR REGEXP RLIKE SOUNDS SIGNED TINYINT MEDIUMINT MEDIUMTEXT LONGTEXT TINYTEXT LONGBLOB MEDIUMBLOB TINYBLOB YEAR DATETIME BIT VARBINARY GEOMETRY POINT FIXED SQL_CALC_FOUND_ROWS SQL_NO_CACHE HIGH LOW DETERMINISTIC CONTAINS MODIFIES READS SQL NO ACTION THAN LESS MAXVALUE MINVALUE SUBPARTITION PARTITIONS LINEAR COALESCE REORGANIZE EXCHANGE INFILE OUTFILE DUMPFILE LINES TERMINATED ENCLOSED ESCAPED OPTIONALLY STARTING CONCURRENT DUAL DAY HOUR MINUTE SECOND MONTH WEEK QUARTER MICROSECOND DAY_HOUR YEAR_MONTH EPOCH DOW DOY CURRENT PRIOR ABSOLUTE RELATIVE FORWARD BACKWARD SCROLL HOLD INSENSITIVE GROUPING SETS ROLLUP CUBE PRECEDING FOLLOWING UNBOUNDED GROUPS TIES PERCENT RESPECT VERBOSE COSTS BUFFERS TIMING SUMMARY SETTINGS WAL FORMAT INHERITS UNLOGGED DOMAIN TYPE AGGREGATE OPERATOR OWNED INCREMENT CYCLE CACHE RESTART VALID LOGIN NOLOGIN SUPERUSER NOSUPERUSER CREATEDB CREATEROLE REPLICATION BYPASSRLS NOINHERIT CONNECT SEQUENCES ROUTINES PUBLICATION SUBSCRIPTION ENCRYPTED AUTHORIZATION SEARCH_PATH ROWTYPE RECORD DIAGNOSTICS STACKED MESSAGE_TEXT ATOMIC OFF ROLES ACCESS METHOD SMALLSERIAL INT2 INT4 INT8 FLOAT4 FLOAT8 VARYING NATIONAL NCHAR NVARCHAR CLOB INET CIDR MACADDR MONEY TSVECTOR TSQUERY XML HSTORE CITEXT OID REGCLASS REGTYPE LISTEN NOTIFY UNLISTEN DISCARD REINDEX CLUSTER CHECKPOINT PREPARED DEALLOCATE PREPARE MOVE FREEZE PARSER DICTIONARY CONFIGURATION TEMPLATE ENCODING LC_COLLATE LC_CTYPE LOCALE ALLOW_CONNECTIONS CONNECTION_LIMIT IS_TEMPLATE ROW_SECURITY POLICIES PERMISSIVE RESTRICTIVE PARALLEL SAFE UNSAFE RESTRICTED COST SUPPORT LEAKPROOF CALLED INPUT TRANSFORM WRAPPER SERVER OPTIONS MAPPING EXTENSIONS VERSION CASCADED RECHECK INCLUDING EXCLUDING DEFAULTS CONSTRAINTS STATISTICS PLAIN EXTERNAL MAIN NORMALIZE ROWID ABORT FAIL GLOB INDEXED NOTNULL ISNULL ATTACH DETACH FTS5 RTREE PLAN"),
        funciones: set("COUNT SUM AVG MIN MAX ROUND COALESCE IFNULL NULLIF UPPER LOWER LENGTH CHAR_LENGTH SUBSTR SUBSTRING TRIM LTRIM RTRIM REPLACE CONCAT CONCAT_WS ABS CEIL CEILING FLOOR POWER SQRT MOD RANDOM RAND NOW CURRENT_DATE CURRENT_TIME CURRENT_TIMESTAMP DATE TIME DATETIME STRFTIME JULIANDAY EXTRACT DATE_TRUNC DATE_PART AGE TO_CHAR TO_DATE DATE_FORMAT DATE_ADD DATE_SUB DATEDIFF CAST CONVERT ROW_NUMBER RANK DENSE_RANK NTILE LAG LEAD FIRST_VALUE LAST_VALUE STRING_AGG GROUP_CONCAT ARRAY_AGG JSON_EXTRACT JSON_OBJECT JSON_ARRAY JSONB_BUILD_OBJECT JSON_BUILD_OBJECT JSONB_SET JSON_AGG JSONB_AGG GREATEST LEAST POSITION INSTR LOCATE LEFT RIGHT LPAD RPAD REVERSE PRINTF FORMAT HEX MD5 SHA2 UUID GEN_RANDOM_UUID NEXTVAL CURRVAL SETVAL LASTVAL LAST_INSERT_ID LAST_INSERT_ROWID CHANGES TOTAL TYPEOF IIF IF EXISTS UNNEST GENERATE_SERIES REGEXP_REPLACE REGEXP_MATCHES SPLIT_PART TO_TIMESTAMP PG_SLEEP SLEEP CURRENT_USER SESSION_USER VERSION DATABASE USER ROW_COUNT FOUND_ROWS JSON_VALUE JSON_UNQUOTE JSON_CONTAINS LOCALTIME LOCALTIMESTAMP CLOCK_TIMESTAMP CURDATE CURTIME SYSDATE UTC_TIMESTAMP UNIX_TIMESTAMP FROM_UNIXTIME STR_TO_DATE TIMESTAMPDIFF TIMESTAMPADD DAYNAME MONTHNAME DAYOFWEEK DAYOFMONTH DAYOFYEAR WEEKDAY LAST_DAY MAKE_INTERVAL MAKE_DATE TO_NUMBER INITCAP BTRIM STRPOS STARTS_WITH TRANSLATE ASCII CHR CHAR REPEAT SPACE SUBSTRING_INDEX FIELD FIND_IN_SET MID UCASE LCASE OCTET_LENGTH QUOTE QUOTE_IDENT QUOTE_LITERAL REGEXP_LIKE REGEXP_SUBSTR STRING_TO_ARRAY ARRAY_TO_STRING ARRAY_LENGTH ARRAY_APPEND CARDINALITY JSONB_EACH JSONB_ARRAY_ELEMENTS JSON_EACH JSON_ARRAY_ELEMENTS JSONB_OBJECT_KEYS JSONB_PRETTY JSONB_TYPEOF TO_JSON TO_JSONB ROW_TO_JSON JSON_TABLE JSON_KEYS JSON_SET JSON_INSERT JSON_REMOVE JSON_LENGTH JSON_ARRAYAGG JSON_OBJECTAGG PERCENTILE_CONT PERCENTILE_DISC MODE STDDEV VARIANCE CORR BOOL_AND BOOL_OR EVERY CUME_DIST PERCENT_RANK NTH_VALUE EXP LN LOG LOG10 PI SIGN TRUNC TRUNCATE DEGREES RADIANS SHA1 SHA256 DIGEST CRYPT ENCODE DECODE TO_BASE64 FROM_BASE64 CONNECTION_ID PG_BACKEND_PID PG_SIZE_PRETTY PG_TOTAL_RELATION_SIZE PG_TYPEOF CURRENT_SCHEMA CURRENT_DATABASE CURRENT_SETTING TXID_CURRENT TO_TSVECTOR TO_TSQUERY PLAINTO_TSQUERY TS_RANK ROW"),
        inicios: set("SELECT INSERT UPDATE DELETE CREATE DROP ALTER WITH BEGIN COMMIT ROLLBACK SAVEPOINT RELEASE START END SHOW EXPLAIN DESCRIBE DESC GRANT REVOKE TRUNCATE SET USE PRAGMA VACUUM ANALYZE CALL DO COPY LOCK REPLACE MERGE RESET DECLARE PREPARE EXECUTE DEALLOCATE REINDEX CLUSTER COMMENT VALUES TABLE IF ELSE ELSEIF ELSIF LOOP WHILE REPEAT LEAVE ITERATE RETURN OPEN FETCH CLOSE CASE WHEN RAISE PERFORM DELIMITER LISTEN NOTIFY UNLISTEN REFRESH SECURITY ATTACH DETACH FLUSH OPTIMIZE CHECK REPAIR KILL INSTALL LOAD HANDLER SIGNAL RESIGNAL GET XA CHECKPOINT DISCARD IMPORT SOURCE UNTIL EXCEPTION FOR FOREACH NULL CONTINUE EXIT RENAME UNLOCK ABORT MOVE UNINSTALL CACHE PURGE RESTART CHANGE STOP CLONE HELP BINLOG UPSERT STATUS"),
        fragmentos: set("WHERE FROM JOIN INNER LEFT RIGHT FULL CROSS NATURAL ON USING GROUP ORDER HAVING LIMIT OFFSET FETCH UNION INTERSECT EXCEPT RETURNING AND OR NOT PRIMARY FOREIGN UNIQUE CONSTRAINT REFERENCES DEFAULT INTO OVER PARTITION WINDOW FILTER AS ADD MODIFY LIKE ILIKE IN BETWEEN IS EXISTS DISTINCT ALL ANY NULLS COLLATE LATERAL ESCAPE"),
        tipos: set("INTEGER INT BIGINT SMALLINT TINYINT MEDIUMINT SERIAL BIGSERIAL SMALLSERIAL TEXT VARCHAR CHAR BOOLEAN BOOL REAL NUMERIC DECIMAL FLOAT DOUBLE DATE TIME TIMESTAMP TIMESTAMPTZ DATETIME INTERVAL JSON JSONB BLOB BYTEA UUID ENUM MONEY INET LONGTEXT MEDIUMTEXT TINYTEXT YEAR BIT VARBINARY CITEXT XML POINT GEOMETRY"),
        sistema: set("sqlite_master sqlite_schema sqlite_sequence information_schema pg_catalog pg_tables pg_stat_activity pg_indexes pg_roles pg_policies dual mysql performance_schema sys"),
    })
}

fn kw(v: &HashSet<&'static str>, w: &str) -> bool {
    v.contains(w.to_uppercase().as_str())
}

// ---------------------------------------------------------------- textos

/// Distancia de edición con transposiciones (FORM → FROM cuesta 1).
pub fn distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.to_uppercase().chars().collect();
    let b: Vec<char> = b.to_uppercase().chars().collect();
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, r) in d.iter_mut().enumerate() {
        r[0] = i;
    }
    for j in 0..=b.len() {
        d[0][j] = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            d[i][j] = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d[i][j] = d[i][j].min(d[i - 2][j - 2] + 1);
            }
        }
    }
    d[a.len()][b.len()]
}

/// La candidata más parecida si el error es pequeño para su longitud.
pub fn similar<'a, I: IntoIterator<Item = &'a str>>(word: &str, cands: I) -> Option<String> {
    let n = word.chars().count();
    if n < 3 {
        return None;
    }
    let max = if n <= 5 { 1 } else { 2 };
    let mut best: Option<(&str, usize)> = None;
    for c in cands {
        if (c.chars().count() as isize - n as isize).unsigned_abs() > max {
            continue;
        }
        let d = distance(word, c);
        if best.is_none_or(|b| d < b.1) {
            best = Some((c, d));
        }
    }
    best.filter(|b| b.1 > 0 && b.1 <= max).map(|b| b.0.to_string())
}

// ---------------------------------------------------------------- tokens

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TT {
    Word,
    Num,
    Str,
    Quoted,
    Comment,
    Sym,
}

#[derive(Clone, Debug)]
struct Tok {
    tt: TT,
    a: usize,
    b: usize,
    text: String,
    open: bool,
    meta: bool,
    cut: bool,
}

impl Tok {
    fn is(&self, w: &str) -> bool {
        self.tt == TT::Word && self.text.eq_ignore_ascii_case(w)
    }
    fn up(&self) -> String {
        self.text.to_uppercase()
    }
    fn sym(&self, s: &str) -> bool {
        self.tt == TT::Sym && self.text == s
    }
}

fn tokenize(s: &str, mysql: bool) -> Vec<Tok> {
    let cs: Vec<(usize, char)> = s.char_indices().collect();
    let n = cs.len();
    let pos = |k: usize| if k < n { cs[k].0 } else { s.len() };
    let ch = |k: usize| if k < n { cs[k].1 } else { '\0' };
    let mut out = Vec::new();
    let mut k = 0;
    let mut delim = ";".to_string();
    let line_end = |k: usize| {
        let mut j = k;
        while j < n && cs[j].1 != '\n' {
            j += 1;
        }
        j
    };
    let tok = |tt, a: usize, b: usize, text: String| Tok { tt, a: pos(a), b: pos(b), text, open: false, meta: false, cut: false };
    while k < n {
        let c = ch(k);
        let next = ch(k + 1);
        if c.is_whitespace() {
            k += 1;
            continue;
        }
        let line_start = {
            let mut j = k;
            let mut yes = true;
            while j > 0 {
                j -= 1;
                if cs[j].1 == '\n' {
                    break;
                }
                if !cs[j].1.is_whitespace() {
                    yes = false;
                    break;
                }
            }
            yes
        };
        // metacomandos de psql / mysql (\dt, \d tabla, \G…) y de sqlite3 (.tables)
        if line_start && (c == '\\' || c == '.' && next.is_ascii_alphabetic()) {
            let f = line_end(k);
            let mut t = tok(TT::Comment, k, f, s[pos(k)..pos(f)].to_string());
            t.meta = true;
            out.push(t);
            k = f;
            continue;
        }
        if line_start && (c == 'D' || c == 'd') && s[pos(k)..].len() > 9 && s[pos(k)..pos(k) + 9].eq_ignore_ascii_case("DELIMITER") && ch(k + 9).is_whitespace() {
            let f = line_end(k);
            let d = s[pos(k + 9)..pos(f)].trim();
            if !d.is_empty() {
                delim = d.to_string();
            }
            let mut t = tok(TT::Comment, k, f, s[pos(k)..pos(f)].to_string());
            t.meta = true;
            out.push(t);
            k = f;
            continue;
        }
        if delim != ";" && s[pos(k)..].starts_with(delim.as_str()) {
            let dl = delim.chars().count();
            let mut t = tok(TT::Sym, k, k + dl, ";".into());
            t.cut = true;
            out.push(t);
            k += dl;
            continue;
        }
        if c == '-' && next == '-' || mysql && c == '#' {
            let f = line_end(k);
            out.push(tok(TT::Comment, k, f, s[pos(k)..pos(f)].to_string()));
            k = f;
            continue;
        }
        if c == '/' && next == '*' {
            let a = pos(k);
            let f = s[a + 2..].find("*/").map(|i| a + 2 + i + 2).unwrap_or(s.len());
            let fk = cs.partition_point(|x| x.0 < f);
            out.push(tok(TT::Comment, k, fk, s[a..f].to_string()));
            k = fk;
            continue;
        }
        if c == '\'' || c == '"' && mysql {
            let mut j = k + 1;
            let mut closed = false;
            while j < n {
                if cs[j].1 == c {
                    if ch(j + 1) == c {
                        j += 2;
                        continue;
                    }
                    closed = true;
                    j += 1;
                    break;
                }
                if cs[j].1 == '\\' && mysql {
                    j += 1;
                }
                j += 1;
            }
            let j = j.min(n);
            let mut t = tok(TT::Str, k, j, s[pos(k)..pos(j)].to_string());
            t.open = !closed;
            out.push(t);
            k = j;
            continue;
        }
        if c == '$' && (next == '$' || next.is_alphabetic()) {
            let a = pos(k);
            if let Some(ci) = s[a + 1..].find('$') {
                let tag_end = a + 1 + ci;
                if s[a + 1..tag_end].chars().all(|x| x.is_alphanumeric() || x == '_') {
                    let tag = &s[a..=tag_end];
                    let (f, open) = match s[tag_end + 1..].find(tag) {
                        Some(i) => (tag_end + 1 + i + tag.len(), false),
                        None => (s.len(), true),
                    };
                    let fk = cs.partition_point(|x| x.0 < f);
                    let mut t = tok(TT::Str, k, fk, s[a..f].to_string());
                    t.open = open;
                    out.push(t);
                    k = fk;
                    continue;
                }
            }
        }
        if c == '"' || c == '`' || c == '[' && !mysql {
            let close = if c == '[' { ']' } else { c };
            let mut j = k + 1;
            while j < n && cs[j].1 != close {
                j += 1;
            }
            let open = j >= n;
            let inner = s[pos(k + 1)..pos(j.min(n))].to_string();
            let mut t = tok(TT::Quoted, k, (j + 1).min(n), inner);
            t.open = open;
            out.push(t);
            k = (j + 1).min(n);
            continue;
        }
        if c.is_ascii_digit() || c == '.' && next.is_ascii_digit() {
            let mut j = k;
            while j < n && (cs[j].1.is_alphanumeric() || cs[j].1 == '.') {
                j += 1;
            }
            out.push(tok(TT::Num, k, j, s[pos(k)..pos(j)].to_string()));
            k = j;
            continue;
        }
        if c.is_alphabetic() || c == '_' || c == '@' {
            let mut j = k + 1;
            while j < n && (cs[j].1.is_alphanumeric() || cs[j].1 == '_' || cs[j].1 == '$') {
                j += 1;
            }
            out.push(tok(TT::Word, k, j, s[pos(k)..pos(j)].to_string()));
            k = j;
            continue;
        }
        out.push(tok(TT::Sym, k, k + 1, c.to_string()));
        k += 1;
    }
    out
}

/// Divide en sentencias por ';' (fuera de literales y de cuerpos BEGIN…END de procedimientos).
fn sentences(toks: &[Tok]) -> Vec<Vec<Tok>> {
    let mut r = Vec::new();
    let mut act: Vec<Tok> = Vec::new();
    let mut depth = 0;
    let mut own_delim = false;
    for t in toks {
        if t.meta && t.text.trim_start().to_uppercase().starts_with("DELIMITER") {
            own_delim = !t.text.trim().ends_with(" ;");
        }
        if t.tt == TT::Comment {
            continue;
        }
        if t.is("BEGIN") && act.iter().any(|x| x.is("PROCEDURE") || x.is("FUNCTION") || x.is("TRIGGER") || x.is("EVENT")) {
            depth += 1;
        }
        if t.is("END") && depth > 0 && !act.last().is_some_and(|x| x.is("CASE")) {
            depth -= 1;
        }
        if t.cut {
            if !act.is_empty() {
                r.push(std::mem::take(&mut act));
            }
            depth = 0;
            continue;
        }
        if t.sym(";") && depth == 0 && !own_delim {
            if !act.is_empty() {
                r.push(std::mem::take(&mut act));
            }
            continue;
        }
        act.push(t.clone());
    }
    if !act.is_empty() {
        r.push(act);
    }
    r
}

/// Tramos [a, b) de cada sentencia ejecutable del texto (sin metacomandos ni DELIMITER).
pub fn statements(text: &str, d: Dialect) -> Vec<(usize, usize)> {
    if d == Dialect::Mongo {
        return mongo_statements(text);
    }
    if d == Dialect::Redis {
        let mut out = Vec::new();
        let mut off = 0;
        for line in text.split_inclusive('\n') {
            let t = line.trim();
            if !t.is_empty() && !t.starts_with('#') && !t.starts_with("//") {
                let a = off + line.find(t).unwrap_or(0);
                out.push((a, a + t.len()));
            }
            off += line.len();
        }
        return out;
    }
    let toks = tokenize(text, d == Dialect::MySql);
    let mut out: Vec<(usize, usize)> = sentences(&toks).iter().map(|st| (st[0].a, st.last().map(|t| t.b).unwrap_or(st[0].b))).collect();
    // Metacomandos (\dt, .tables): cada uno es una "sentencia" de consola.
    for t in toks.iter().filter(|t| t.meta && !t.text.trim_start().to_uppercase().starts_with("DELIMITER")) {
        out.push((t.a, t.b));
    }
    out.sort();
    out
}

/// La sentencia que contiene la posición (o la última antes de ella).
pub fn statement_at(text: &str, d: Dialect, pos: usize) -> Option<(usize, usize)> {
    let all = statements(text, d);
    all.iter().copied().find(|(a, b)| *a <= pos && pos <= *b).or_else(|| all.iter().copied().rev().find(|(_, b)| *b <= pos)).or_else(|| all.first().copied())
}

#[derive(Default)]
struct Scope {
    alias: HashMap<String, String>, // alias (minúsculas) → tabla
    tables: Vec<String>,
    col_alias: HashSet<String>,
}

fn lc(s: &str) -> String {
    s.to_lowercase()
}

struct Sch {
    tabs: HashMap<String, Table>, // nombre en minúsculas
}

impl Sch {
    fn get(&self, n: &str) -> Option<&Table> {
        self.tabs.get(&lc(n))
    }
    fn has(&self, n: &str) -> bool {
        self.tabs.contains_key(&lc(n))
    }
}

fn analyze(st: &[Tok], sch: &Sch) -> Scope {
    let v = vocab();
    let mut a = Scope::default();
    let wordish = |t: &Tok| t.tt == TT::Word || t.tt == TT::Quoted;
    for i in 0..st.len() {
        let t = &st[i];
        if t.tt != TT::Word {
            continue;
        }
        if t.is("AS") && i + 1 < st.len() && wordish(&st[i + 1]) && !(i + 2 < st.len() && st[i + 2].sym("(")) {
            a.col_alias.insert(lc(&st[i + 1].text));
        }
        let is_src = t.is("FROM") || t.is("JOIN") || t.is("UPDATE") || t.is("INTO") || t.is("TABLE") && i > 0 && (st[i - 1].is("ALTER") || st[i - 1].is("TRUNCATE"));
        if !is_src {
            continue;
        }
        let mut j = i + 1;
        while j < st.len() {
            if st[j].is("ONLY") || st[j].is("LATERAL") {
                j += 1;
            }
            if j >= st.len() || !wordish(&st[j]) || st[j].tt == TT::Word && kw(&v.palabras, &st[j].text) && !sch.has(&st[j].text) {
                break;
            }
            let mut name = st[j].text.clone();
            if j + 2 < st.len() && st[j + 1].sym(".") && wordish(&st[j + 2]) {
                j += 2;
                name = st[j].text.clone();
            }
            if !a.tables.iter().any(|x| x.eq_ignore_ascii_case(&name)) {
                a.tables.push(name.clone());
            }
            j += 1;
            if j < st.len() && st[j].is("AS") {
                j += 1;
            }
            if j < st.len()
                && wordish(&st[j])
                && (!kw(&v.palabras, &st[j].text) || st[j].tt == TT::Quoted)
                && !(st[j].tt == TT::Word && st[j].text.chars().count() >= 3 && CLAUSULAS.iter().any(|c| c.starts_with(&st[j].up())))
            {
                a.alias.insert(lc(&st[j].text), name.clone());
                j += 1;
            }
            if j < st.len() && st[j].sym(",") && t.is("FROM") {
                j += 1;
                continue;
            }
            break;
        }
    }
    for n in a.tables.clone() {
        a.alias.entry(lc(&n)).or_insert(n);
    }
    a
}

/// Tablas que el propio script crea (CREATE TABLE/VIEW) y nombres de CTE.
fn created(toks: &[Tok]) -> HashSet<String> {
    let mut h = HashSet::new();
    let s: Vec<&Tok> = toks.iter().filter(|t| t.tt != TT::Comment).collect();
    for i in 0..s.len() {
        if s[i].is("CREATE") {
            let mut j = i + 1;
            while j < s.len() && ["TEMP", "TEMPORARY", "OR", "REPLACE", "UNLOGGED", "MATERIALIZED", "GLOBAL", "LOCAL"].iter().any(|w| s[j].is(w)) {
                j += 1;
            }
            if j < s.len() && (s[j].is("TABLE") || s[j].is("VIEW")) {
                j += 1;
                if j + 2 < s.len() && s[j].is("IF") {
                    j += 3;
                }
                if j < s.len() {
                    let mut n = s[j].text.clone();
                    if j + 2 < s.len() && s[j + 1].sym(".") {
                        n = s[j + 2].text.clone();
                    }
                    h.insert(lc(&n));
                }
            }
        }
        if (s[i].is("WITH") || s[i].sym(",")) && i + 2 < s.len() && matches!(s[i + 1].tt, TT::Word | TT::Quoted) && (s[i + 2].is("AS") || s[i + 2].sym("(")) {
            h.insert(lc(&s[i + 1].text));
        }
        if s[i].is("RENAME") && i + 2 < s.len() && s[i + 1].is("TO") {
            h.insert(lc(&s[i + 2].text));
        }
    }
    h
}

/// ¿Esta palabra está en posición de nombre y no de palabra clave?
fn is_name(t: &Tok, prev: Option<&Tok>, next: Option<&Tok>) -> bool {
    let v = vocab();
    if let Some(p) = prev {
        if [",", "(", ".", ":"].iter().any(|x| p.sym(x)) || p.tt == TT::Word && ["AS", "TABLE", "COLUMN", "INDEX", "VIEW"].contains(&p.up().as_str()) {
            return true;
        }
    }
    if let Some(nx) = next {
        if [",", ")", "=", ".", "<", ">", ":", "+", "-", "*", "/"].iter().any(|x| nx.sym(x)) {
            return true;
        }
        if nx.tt == TT::Word && (kw(&v.tipos, &nx.text) || ["IS", "IN", "LIKE", "ILIKE", "BETWEEN", "ASC", "DESC", "NOT", "AS"].contains(&nx.up().as_str())) {
            return true;
        }
    }
    let upper = t.text == t.up();
    !upper && CLAUSULAS.iter().all(|c| distance(&t.text, c) > 1)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Diag {
    pub a: usize,
    pub b: usize,
    /// 1 error, 2 aviso, 3 información (como en LSP).
    pub severity: i32,
    pub message: String,
}

fn starts_line(s: &str, pos: usize) -> bool {
    for c in s[..pos].chars().rev() {
        if c == '\n' {
            return true;
        }
        if !c.is_whitespace() {
            return false;
        }
    }
    true
}

fn sch_now() -> (Sch, Dialect, bool) {
    SCHEMA.with(|s| {
        let s = s.borrow();
        let tabs = s.tables.iter().map(|t| (lc(&t.name), t.clone())).collect();
        (Sch { tabs }, s.dialect, s.live)
    })
}

/// Diagnósticos del texto con el esquema de la conexión abierta.
const CLAUSULAS_TRAS_COMA: &[&str] = &["FROM", "WHERE", "GROUP", "ORDER", "HAVING", "LIMIT", "INTO", "VALUES", "SET", "UNION", "ON"];

pub fn lint(text: &str, d: Dialect) -> Vec<Diag> {
    if d == Dialect::Redis {
        return lint_redis(text);
    }
    if d == Dialect::Mongo {
        return lint_mongo(text);
    }
    let v = vocab();
    let mysql = d == Dialect::MySql;
    let (sch, _, _) = sch_now();
    let mut res = Vec::new();
    let toks = tokenize(text, mysql);
    let made = created(&toks);
    let all_cols: HashSet<String> = sch.tabs.values().flat_map(|t| t.cols.iter().map(|c| lc(&c.name))).collect();
    let mut add = |a: usize, b: usize, sev: i32, m: String| res.push(Diag { a, b, severity: sev, message: m });
    for t in toks.iter().filter(|t| t.open) {
        add(t.a, t.b.min(t.a + 40), 1, if t.tt == TT::Str { "Falta cerrar la comilla de este texto.".into() } else { "Falta cerrar este nombre entre comillas.".into() });
    }
    for st in sentences(&toks) {
        let first = &st[0];
        if first.tt == TT::Sym && ["\\", ".", "("].iter().any(|x| first.sym(x)) {
            continue;
        }
        let sc = analyze(&st, &sch);
        let head = first.up();
        // 1) palabra inicial
        if first.tt == TT::Word && !kw(&v.inicios, &first.text) {
            let p = if kw(&v.fragmentos, &first.text) || kw(&v.palabras, &first.text) || kw(&v.funciones, &first.text) {
                None
            } else {
                similar(&first.text, v.inicios.iter().copied().filter(|x| x.len() > 2)).or_else(|| similar(&first.text, CLAUSULAS.iter().copied()))
            };
            match &p {
                Some(p) => add(first.a, first.b, 1, format!("«{}» no es una orden SQL. ¿Quisiste decir {p}?", first.text)),
                None => add(
                    first.a,
                    first.b,
                    3,
                    format!("Esto es un fragmento: «{} …» va dentro de una sentencia completa (SELECT …, CREATE TABLE …). Solo no se puede ejecutar.", first.text),
                ),
            }
            if p.is_none() {
                continue;
            }
        }
        // 2) paréntesis
        let mut stack = Vec::new();
        for t in st.iter().filter(|x| x.sym("(") || x.sym(")")) {
            if t.sym("(") {
                stack.push(t.a);
            } else if stack.pop().is_none() {
                add(t.a, t.a + 1, 1, "Este paréntesis «)» no tiene su «(» de apertura.".into());
            }
        }
        for a in stack {
            add(a, a + 1, 1, "Falta cerrar este paréntesis «(».".into());
        }
        // 2b) coma colgante: «SELECT a, FROM t», «(a, b,)»
        for w in st.windows(2) {
            if w[0].sym(",") && (w[1].sym(")") || (w[1].tt == TT::Word && CLAUSULAS_TRAS_COMA.contains(&w[1].up().as_str()))) {
                add(w[0].a, w[0].a + 1, 1, format!("Sobra esta coma: detrás viene «{}».", w[1].text));
            }
        }
        // 3) erratas, tablas y columnas
        let creating = ["CREATE", "ALTER", "DROP", "GRANT", "REVOKE", "COMMENT"].contains(&head.as_str());
        for i in 0..st.len() {
            let t = &st[i];
            let prev = if i > 0 { Some(&st[i - 1]) } else { None };
            let next = st.get(i + 1);
            // tabla.columna / alias.columna
            if matches!(t.tt, TT::Word | TT::Quoted) && prev.is_some_and(|p| p.sym(".")) && i >= 2 && matches!(st[i - 2].tt, TT::Word | TT::Quoted) {
                let q = lc(&st[i - 2].text);
                if let Some(tab) = sc.alias.get(&q).and_then(|n| sch.get(n))
                    && t.text != "*"
                    && !tab.cols.iter().any(|c| c.name.eq_ignore_ascii_case(&t.text))
                {
                    let p = similar(&t.text, tab.cols.iter().map(|c| c.name.as_str()));
                    let extra = match p {
                        Some(p) => format!(" ¿Quisiste decir «{p}»?"),
                        None => format!(" Columnas: {}.", tab.cols.iter().take(10).map(|c| c.name.as_str()).collect::<Vec<_>>().join(", ")),
                    };
                    add(t.a, t.b, 1, format!("La tabla {} no tiene la columna «{}».{extra}", tab.name, t.text));
                }
                continue;
            }
            if t.tt != TT::Word || next.is_some_and(|n| n.sym(".")) {
                continue;
            }
            let u = t.up();
            let l = lc(&t.text);
            let known = kw(&v.palabras, &u)
                || kw(&v.funciones, &u)
                || sch.has(&t.text)
                || made.contains(&l)
                || sc.alias.contains_key(&l)
                || sc.col_alias.contains(&l)
                || all_cols.contains(&l)
                || t.text.starts_with('@')
                || v.sistema.contains(l.as_str());
            let after = prev.filter(|p| p.tt == TT::Word).map(|p| p.up()).unwrap_or_default();
            let wants_table = ["FROM", "JOIN", "INTO", "UPDATE"].contains(&after.as_str()) || after == "TABLE" && i >= 2 && ["TRUNCATE", "ALTER"].contains(&st[i - 2].up().as_str());
            if wants_table && !creating && !sch.tabs.is_empty() && !(next.is_some_and(|n| n.sym("(")) && after != "INTO") {
                if !sch.has(&t.text) && !made.contains(&l) && !v.sistema.contains(l.as_str()) && !kw(&v.palabras, &u) {
                    let p = similar(&t.text, sch.tabs.values().map(|t| t.name.as_str()));
                    let extra = match p {
                        Some(p) => format!(" ¿Quisiste decir «{p}»?"),
                        None => format!(" Tablas: {}.", sch.tabs.values().take(10).map(|t| t.name.as_str()).collect::<Vec<_>>().join(", ")),
                    };
                    add(t.a, t.b, 1, format!("La tabla «{}» no existe.{extra}", t.text));
                }
                continue;
            }
            if known || i == 0 {
                continue;
            }
            let after_as = prev.is_some_and(|p| p.is("AS"));
            let clause = if next.is_some_and(|n| n.sym("(")) || is_name(t, prev, next) { None } else { similar(&t.text, CLAUSULAS.iter().copied()) };
            if let Some(c) = clause.filter(|_| !after_as) {
                add(t.a, t.b, 1, format!("«{}» no es una palabra de SQL. ¿Quisiste decir {c}?", t.text));
                continue;
            }
            let cols: Vec<&str> = sc.tables.iter().filter_map(|x| sch.get(x)).flat_map(|t| t.cols.iter().map(|c| c.name.as_str())).collect();
            if !cols.is_empty() && !after_as && !next.is_some_and(|n| n.sym("(")) {
                if let Some(col) = similar(&t.text, cols.iter().copied()) {
                    add(t.a, t.b, 2, format!("«{}» no es una columna de {}. ¿Quisiste decir «{col}»?", t.text, sc.tables.join(", ")));
                }
            }
        }
        // 4) UPDATE / DELETE sin WHERE
        if (head == "UPDATE" || head == "DELETE") && !st.iter().any(|x| x.is("WHERE")) {
            add(first.a, first.b, 2, format!("{head} sin WHERE afecta a TODAS las filas de la tabla. Si no es lo que quieres, añade WHERE."));
        }
        // 5) SELECT *
        for i in 1..st.len() {
            if st[i].sym("*") && (st[i - 1].is("SELECT") || st[i - 1].is("DISTINCT")) {
                add(st[i].a, st[i].b, 3, "SELECT * trae todas las columnas. En informes es mejor nombrar solo las que necesitas.".into());
            }
        }
        // 6) = NULL
        for i in 1..st.len() {
            if st[i].is("NULL")
                && ["=", ">", "<"].iter().any(|x| st[i - 1].sym(x))
                && !(i >= 2 && [":", "!", "<"].iter().any(|x| st[i - 2].sym(x)))
                && !["UPDATE", "SET", "INSERT"].contains(&head.as_str())
            {
                add(st[i - 1].a, st[i].b, 2, "Comparar con = NULL nunca es verdadero. Usa IS NULL (o IS NOT NULL).".into());
            }
        }
        // 7) comillas dobles usadas como texto
        if !mysql && !["CREATE", "ALTER"].contains(&head.as_str()) {
            for i in 1..st.len() {
                let t = &st[i];
                let p = &st[i - 1];
                if t.tt == TT::Quoted
                    && !t.text.is_empty()
                    && (["=", "<", ">", "(", ","].iter().any(|x| p.sym(x)) || p.is("LIKE"))
                    && !sch.has(&t.text)
                    && !all_cols.contains(&lc(&t.text))
                    && !sc.alias.contains_key(&lc(&t.text))
                {
                    add(t.a, t.b, 2, format!("Las comillas dobles son para nombres de tablas o columnas. Para texto usa comillas simples: '{}'.", t.text));
                }
            }
        }
        // 8) falta ';' entre sentencias
        if ["SELECT", "INSERT", "UPDATE", "DELETE"].contains(&head.as_str()) && !st.iter().any(|x| x.is("TRIGGER") || x.is("PROCEDURE") || x.is("FUNCTION")) {
            for i in 1..st.len() {
                let t = &st[i];
                if t.tt != TT::Word || !["SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "DROP", "ALTER", "BEGIN", "COMMIT"].contains(&t.up().as_str()) {
                    continue;
                }
                let b = &st[i - 1];
                if b.sym("(") || b.sym(",") || b.tt == TT::Word && ["UNION", "ALL", "EXCEPT", "INTERSECT", "AS", "EXISTS", "IN", "THEN", "ELSE", "ON", "DO", "FOR"].contains(&b.up().as_str()) {
                    continue;
                }
                if head == "INSERT" && t.is("SELECT") {
                    continue;
                }
                if !starts_line(text, t.a) {
                    continue;
                }
                add(b.b.saturating_sub(1), b.b, 2, format!("Falta «;» al final de esta sentencia: la siguiente ({}) empieza en otra línea.", t.up()));
                break;
            }
        }
        // 9) MySQL ignora REFERENCES escrito en la columna (sólo vale FOREIGN KEY (…) REFERENCES)
        if mysql && head == "CREATE" && st.iter().any(|x| x.is("TABLE")) {
            for i in 1..st.len() {
                if st[i].is("REFERENCES") {
                    let mut j = i;
                    let mut fk = false;
                    while j > 0 {
                        j -= 1;
                        if st[j].sym(",") || st[j].sym("(") && j > 0 && st[j - 1].is("TABLE") {
                            break;
                        }
                        if st[j].is("FOREIGN") || st[j].is("CONSTRAINT") {
                            fk = true;
                            break;
                        }
                    }
                    if !fk {
                        add(st[i].a, st[i].b, 2, "MySQL ignora REFERENCES escrito en la propia columna: no crea la clave foránea. Usa FOREIGN KEY (col) REFERENCES tabla(col) al final.".into());
                    }
                }
            }
        }
    }
    res.sort_by_key(|d| (d.a, d.b));
    res
}

/// Argumentos de una línea de Redis con su posición (comillas como redis-cli).
fn redis_words(line: &str, base: usize) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let a = i;
        if b[i] == b'"' || b[i] == b'\'' {
            let q = b[i];
            i += 1;
            while i < b.len() && b[i] != q {
                if b[i] == b'\\' && q == b'"' {
                    i += 1;
                }
                i += 1;
            }
            i = (i + 1).min(b.len());
            out.push((base + a, base + i, line[a + 1..i.saturating_sub(1).max(a + 1)].to_string()));
        } else {
            while i < b.len() && !b[i].is_ascii_whitespace() {
                i += 1;
            }
            out.push((base + a, base + i, line[a..i].to_string()));
        }
    }
    out
}

fn lint_redis(text: &str) -> Vec<Diag> {
    let cards = cards(Dialect::Redis);
    let keys = SCHEMA.with(|s| s.borrow().keys.clone());
    let mut res = Vec::new();
    let mut off = 0;
    for line in text.split_inclusive('\n') {
        let t = line.trim_start();
        let base = off + (line.len() - t.len());
        off += line.len();
        if t.trim().is_empty() || t.starts_with('#') || t.starts_with("//") {
            continue;
        }
        let w = redis_words(t.trim_end(), base);
        let Some((a, b, name)) = w.first().cloned() else { continue };
        let args = w.len() - 1;
        if t.trim_end().matches('"').count() % 2 == 1 {
            res.push(Diag { a, b: base + t.trim_end().len(), severity: 1, message: "Falta cerrar unas comillas.".into() });
        }
        // comandos de dos palabras del catálogo (CONFIG GET, CLIENT LIST…): basta con la primera
        let card = cards.iter().find(|c| c.name.eq_ignore_ascii_case(&name) || c.name.split(' ').next().is_some_and(|f| f.eq_ignore_ascii_case(&name)));
        let Some(card) = card else {
            let mut names: Vec<&str> = cards.iter().map(|c| c.name.as_str()).collect();
            names.extend(["HELLO", "AUTH", "SELECT", "OBJECT", "MEMORY", "SLOWLOG", "LATENCY", "COMMAND", "WAIT", "ROLE", "LOLWUT", "INFO"]);
            if names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
                continue;
            }
            let m = match similar(&name, names.iter().copied()) {
                Some(p) => format!("«{name}» no es un comando de Redis. ¿Quisiste decir {p}?"),
                None => format!("«{name}» no es un comando de Redis que conozca."),
            };
            res.push(Diag { a, b, severity: 2, message: m });
            continue;
        };
        if (args as i64) < card.min || card.max >= 0 && (args as i64) > card.max {
            let want = if card.max < 0 {
                format!("al menos {}", card.min)
            } else if card.max == card.min {
                format!("{}", card.min)
            } else {
                format!("entre {} y {}", card.min, card.max)
            };
            res.push(Diag { a, b, severity: 1, message: format!("{} lleva {want} argumento(s) y tiene {args}. Sintaxis: {}", card.name, card.syntax) });
        }
        if !card.key_type.is_empty() && args >= 1 {
            let (ka, kb, key) = &w[1];
            if let Some(ty) = keys.get(key)
                && !ty.eq_ignore_ascii_case(&card.key_type)
            {
                res.push(Diag {
                    a: *ka,
                    b: *kb,
                    severity: 2,
                    message: format!("La clave «{key}» es de tipo {ty} y {} trabaja con {}: daría WRONGTYPE. Usa TYPE {key}.", card.name, card.key_type),
                });
            }
        }
        if !card.caution.is_empty() && ["KEYS", "FLUSHALL", "FLUSHDB"].contains(&card.name.as_str()) {
            res.push(Diag { a, b, severity: 3, message: card.caution.clone() });
        }
    }
    res
}

// ---------------------------------------------------------------- autocompletado

fn in_literal(text: &str, pos: usize, hash: bool) -> bool {
    let b = text.as_bytes();
    let (mut s, mut d, mut line, mut block) = (false, false, false, false);
    let mut i = 0;
    while i < pos.min(b.len()) {
        let c = b[i];
        let n = b.get(i + 1).copied().unwrap_or(0);
        if line {
            if c == b'\n' {
                line = false;
            }
        } else if block {
            if c == b'*' && n == b'/' {
                block = false;
                i += 1;
            }
        } else if s {
            if c == b'\'' {
                s = false;
            }
        } else if d {
            if c == b'"' {
                d = false;
            }
        } else if c == b'-' && n == b'-' || hash && c == b'#' {
            line = true;
        } else if c == b'/' && n == b'*' {
            block = true;
            i += 1;
        } else if c == b'\'' {
            s = true;
        } else if c == b'"' {
            d = true;
        }
        i += 1;
    }
    s || d || line || block
}

fn word_before(text: &str, pos: usize) -> (String, usize) {
    let pos = pos.min(text.len());
    let start = text[..pos].char_indices().rev().take_while(|(_, c)| c.is_alphanumeric() || *c == '_').last().map(|(i, _)| i).unwrap_or(pos);
    (text[start..pos].to_string(), start)
}

fn cased(word: &str, prefix: &str) -> String {
    let lower = !prefix.is_empty() && prefix.chars().all(|c| !c.is_alphabetic() || c.is_lowercase());
    if lower && word.chars().all(|c| !c.is_alphabetic() || c.is_uppercase()) { word.to_lowercase() } else { word.to_string() }
}

/// Sugerencias para el cursor (formato del completado del editor: label, detail, kind, insert, filter).
pub fn complete(text: &str, caret: usize, d: Dialect) -> Vec<Value> {
    let item = |label: &str, detail: &str, kind: &str, insert: &str| json!({ "label": label, "detail": detail, "kind": kind, "insert": insert, "filter": label });
    if d == Dialect::Mongo {
        return complete_mongo(text, caret);
    }
    let (prefix, start) = word_before(text, caret);
    if d == Dialect::Redis {
        let line_start = text[..start].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let before = text[line_start..start].trim();
        if before.is_empty() {
            return cards(d)
                .iter()
                .filter(|c| !c.name.contains(' ') || c.name.split(' ').count() == 2)
                .map(|c| item(&cased(&c.name, &prefix), &c.syntax, "palabra", &(cased(&c.name, &prefix) + " ")))
                .collect();
        }
        let keys = SCHEMA.with(|s| s.borrow().keys.iter().map(|(k, t)| (k.clone(), t.clone())).collect::<Vec<_>>());
        return keys.iter().take(500).map(|(k, t)| item(k, t, "campo", k)).collect();
    }
    if in_literal(text, caret, d == Dialect::MySql) {
        return Vec::new();
    }
    let v = vocab();
    let (sch, _, _) = sch_now();
    let toks = tokenize(text, d == Dialect::MySql);
    let made = created(&toks);
    let sts = sentences(&toks);
    let st = sts.iter().find(|s| s[0].a <= caret && caret <= s.last().map(|t| t.b + 1).unwrap_or(0)).cloned().unwrap_or_default();
    let sc = analyze(&st, &sch);
    let col_item = |t: &Table, c: &Col| {
        let mut det = c.ty.clone();
        if c.pk {
            det += " · clave primaria";
        } else if c.fk {
            det += " · clave foránea";
        }
        item(&c.name, &format!("{} · {det}", t.name), "campo", &c.name)
    };
    // alias.columna
    if start > 0 && text.as_bytes()[start - 1] == b'.' {
        let (q, _) = word_before(text, start - 1);
        let tab = sc.alias.get(&lc(&q)).cloned().unwrap_or(q);
        return sch.get(&tab).map(|t| t.cols.iter().map(|c| col_item(t, c)).collect()).unwrap_or_default();
    }
    let before = text[..start].trim_end();
    let (prev, _) = word_before(before, before.len());
    let table_item = |t: &Table| {
        let rows = if t.rows >= 0 { format!(" · {} filas", t.rows) } else { String::new() };
        item(&t.name, &format!("tabla{rows} · {}", t.cols.iter().take(6).map(|c| c.name.as_str()).collect::<Vec<_>>().join(", ")), "clase", &t.name)
    };
    if ["FROM", "JOIN", "INTO", "UPDATE", "TABLE"].contains(&prev.to_uppercase().as_str()) {
        let mut out: Vec<Value> = sch.tabs.values().map(table_item).collect();
        out.extend(made.iter().map(|m| item(m, "creada en este script", "clase", m)));
        return out;
    }
    let mut out = Vec::new();
    let scope: Vec<&Table> = if sc.tables.is_empty() { sch.tabs.values().collect() } else { sc.tables.iter().filter_map(|x| sch.get(x)).collect() };
    let mut seen = HashSet::new();
    for t in &scope {
        for c in &t.cols {
            if seen.insert(lc(&c.name)) {
                out.push(col_item(t, c));
            }
        }
    }
    for s in SUGERENCIAS {
        let detail = card_for(d, s).map(|c| c.syntax.clone()).unwrap_or_default();
        let w = cased(s, &prefix);
        out.push(item(&w, &detail, "palabra", &w));
    }
    let mut funcs: Vec<&&str> = v.funciones.iter().collect();
    funcs.sort_by_key(|f| f.len());
    for f in funcs {
        let detail = card_for(d, f).map(|c| c.syntax.clone()).unwrap_or_else(|| "función".into());
        let w = cased(f, &prefix);
        out.push(item(&w, &detail, "función", &format!("{w}(")));
    }
    out.extend(sch.tabs.values().map(table_item));
    out
}

// ---------------------------------------------------------------- MongoDB (.mongodb / .mongodb.js)

/// Tramos de cada orden de un script de Mongo: se separan por «;» o por una línea en blanco
/// fuera de llaves/corchetes/paréntesis y textos; también empieza otra orden una línea que
/// arranca con db., show, use o { cuando la anterior ya está cerrada. Sin comentarios // y /* */.
fn mongo_statements(text: &str) -> Vec<(usize, usize)> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let (mut depth, mut start, mut last) = (0i32, None::<usize>, 0usize);
    let push = |out: &mut Vec<(usize, usize)>, start: &mut Option<usize>, last: usize| {
        if let Some(a) = start.take() {
            out.push((a, last));
        }
    };
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        match c {
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = text[i + 2..].find("*/").map(|k| i + 2 + k + 2).unwrap_or(b.len());
                continue;
            }
            b'"' | b'\'' | b'`' => {
                start.get_or_insert(i);
                let mut j = i + 1;
                while j < b.len() && b[j] != c && b[j] != b'\n' {
                    j += if b[j] == b'\\' { 2 } else { 1 };
                }
                i = (j + 1).min(b.len());
                last = i;
                continue;
            }
            b';' if depth <= 0 => {
                push(&mut out, &mut start, last);
                depth = 0;
            }
            b'\n' if start.is_some() => {
                // línea en blanco, u otra orden que empieza en la línea siguiente; con algo sin
                // cerrar, sólo una línea que empieza por «db.» en la primera columna (para que un
                // paréntesis olvidado no se coma el resto del script)
                let next = text[i + 1..].trim_start_matches([' ', '\t', '\r']);
                let blank = next.starts_with('\n') || next.is_empty();
                let new_cmd = ["db.", "db[", "show ", "use ", "{"].iter().any(|p| next.starts_with(p));
                let split = if depth <= 0 { blank || new_cmd } else { text[i + 1..].starts_with("db.") || text[i + 1..].starts_with("db[") };
                if split {
                    push(&mut out, &mut start, last);
                    depth = 0;
                }
            }
            b'(' | b'[' | b'{' => {
                start.get_or_insert(i);
                depth += 1;
                last = i + 1;
            }
            b')' | b']' | b'}' => {
                start.get_or_insert(i);
                depth -= 1;
                last = i + 1;
            }
            _ if c.is_ascii_whitespace() => {}
            _ => {
                start.get_or_insert(i);
                last = i + 1;
            }
        }
        i += 1;
    }
    push(&mut out, &mut start, last);
    // una orden nunca corta un carácter UTF-8
    out.into_iter().filter(|(a, z)| z > a && text.is_char_boundary(*a) && text.is_char_boundary(*z)).collect()
}

const MONGO_COLL_METHODS: &[(&str, &str)] = &[
    ("find", "find({filtro}, {proyección}) · .sort({…}).skip(n).limit(n)"),
    ("findOne", "findOne({filtro})"),
    ("countDocuments", "countDocuments({filtro})"),
    ("estimatedDocumentCount", "estimatedDocumentCount()"),
    ("distinct", "distinct(\"campo\", {filtro})"),
    ("aggregate", "aggregate([{$match: {…}}, {$group: {…}}])"),
    ("insertOne", "insertOne({documento})"),
    ("insertMany", "insertMany([{…}, {…}])"),
    ("updateOne", "updateOne({filtro}, {$set: {…}}, {upsert: true})"),
    ("updateMany", "updateMany({filtro}, {$set: {…}})"),
    ("replaceOne", "replaceOne({filtro}, {documento})"),
    ("deleteOne", "deleteOne({filtro})"),
    ("deleteMany", "deleteMany({filtro})"),
    ("getIndexes", "getIndexes()"),
    ("createIndex", "createIndex({campo: 1}, {unique: true})"),
    ("dropIndex", "dropIndex(\"nombre\")"),
    ("drop", "drop()"),
];

const MONGO_DB_METHODS: &[(&str, &str)] = &[
    ("runCommand", "runCommand({comando: 1})"),
    ("adminCommand", "adminCommand({comando: 1})"),
    ("getCollection", "getCollection(\"nombre\").find()"),
    ("getCollectionNames", "getCollectionNames()"),
    ("stats", "stats()"),
    ("dropDatabase", "dropDatabase()"),
];

const MONGO_OPS: &[&str] = &[
    "eq", "ne", "gt", "gte", "lt", "lte", "in", "nin", "exists", "type", "regex", "and", "or", "nor", "not", "elemMatch", "size", "all", "expr",
    "set", "unset", "inc", "mul", "rename", "push", "pull", "addToSet", "pop", "currentDate", "setOnInsert", "match", "group", "sort", "limit",
    "skip", "project", "lookup", "unwind", "count", "sum", "avg", "min", "max", "first", "last", "addFields", "facet", "out", "merge",
];

fn lint_mongo(text: &str) -> Vec<Diag> {
    let mut res = Vec::new();
    for (a, z) in mongo_statements(text) {
        let s = &text[a..z];
        let low = s.to_lowercase();
        if low == "help" || low.starts_with("show ") || low.starts_with("use ") {
            continue;
        }
        // llaves, corchetes y paréntesis emparejados; textos cerrados
        let b = s.as_bytes();
        let mut stack: Vec<(u8, usize)> = Vec::new();
        let mut i = 0;
        let mut bad: Option<(usize, String)> = None;
        while i < b.len() && bad.is_none() {
            match b[i] {
                q @ (b'"' | b'\'' | b'`') => {
                    let mut j = i + 1;
                    while j < b.len() && b[j] != q {
                        j += if b[j] == b'\\' { 2 } else { 1 };
                    }
                    if j >= b.len() {
                        bad = Some((i, "Falta cerrar unas comillas.".to_string()));
                    }
                    i = j;
                }
                o @ (b'(' | b'[' | b'{') => stack.push((o, i)),
                c @ (b')' | b']' | b'}') => {
                    let want = match c {
                        b')' => b'(',
                        b']' => b'[',
                        _ => b'{',
                    };
                    match stack.pop() {
                        Some((o, _)) if o == want => {}
                        _ => bad = Some((i, format!("«{}» de más o mal emparejado.", c as char))),
                    }
                }
                _ => {}
            }
            i += 1;
        }
        if bad.is_none()
            && let Some((o, p)) = stack.last()
        {
            bad = Some((*p, format!("Falta cerrar «{}».", *o as char)));
        }
        if let Some((p, m)) = bad {
            res.push(Diag { a: a + p, b: (a + p + 1).min(z), severity: 1, message: m });
            continue;
        }
        if s.starts_with('{') || s.starts_with("db[") {
            continue;
        }
        let Some(rest) = s.strip_prefix("db.") else {
            let w = s.find(|c: char| c.is_whitespace() || c == '(').unwrap_or(s.len());
            res.push(Diag {
                a,
                b: a + w,
                severity: 2,
                message: "No es una orden de Mongo: usa db.coleccion.find({…}), un comando JSON {\"ping\": 1}, show dbs, show collections o use <base>.".into(),
            });
            continue;
        };
        // db.coleccion.método( — el método es lo último antes del primer «(»
        let Some(par) = rest.find('(') else { continue };
        let path = &rest[..par];
        let (coll, method) = path.rsplit_once('.').unwrap_or(("", path));
        let method = method.trim();
        let known: Vec<&str> = if coll.is_empty() { MONGO_DB_METHODS.iter().map(|m| m.0).collect() } else { MONGO_COLL_METHODS.iter().map(|m| m.0).chain(["count"]).collect() };
        if !known.contains(&method) {
            let ma = a + 3 + path.trim_end().len() - method.len();
            let m = match similar(method, known.iter().copied()) {
                Some(p) => format!("«{method}» no es un método que conozca. ¿Quisiste decir {p}?"),
                None => format!("«{method}» no es un método que conozca ({}).", known.join(", ")),
            };
            res.push(Diag { a: ma, b: ma + method.len(), severity: 2, message: m });
        }
    }
    res
}

fn complete_mongo(text: &str, caret: usize) -> Vec<Value> {
    let item = |label: &str, detail: &str, kind: &str, insert: &str| json!({ "label": label, "detail": detail, "kind": kind, "insert": insert, "filter": label });
    let (_, start) = word_before(text, caret);
    let before = &text[..start];
    // operadores: $gt, $set, $match…
    if before.ends_with('$') {
        // el editor filtra por la palabra (sin el $), así que el filtro va sin él
        return MONGO_OPS.iter().map(|o| json!({ "label": format!("${o}"), "detail": "operador", "kind": "palabra", "insert": o, "filter": o })).collect();
    }
    // lo que va antes de la palabra: «db.» o «db.coleccion.»
    let tok_start = before
        .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.' || c == '-' || c == '$'))
        .map(|i| i + before[i..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(0);
    let tok = &before[tok_start..];
    if tok == "db." {
        let mut v: Vec<Value> = SCHEMA.with(|s| {
            let s = s.borrow();
            let mut seen = HashSet::new();
            s.tables.iter().filter(|t| seen.insert(t.name.clone())).take(500).map(|t| item(&t.name, &format!("colección · {}", t.schema), "campo", &t.name)).collect()
        });
        v.extend(MONGO_DB_METHODS.iter().map(|(m, d)| item(m, d, "palabra", &format!("{m}("))));
        return v;
    }
    if tok.starts_with("db.") && tok.ends_with('.') {
        return MONGO_COLL_METHODS.iter().map(|(m, d)| item(m, d, "palabra", &format!("{m}("))).collect();
    }
    if tok.is_empty() && (before.trim_end_matches([' ', '\t']).is_empty() || before.trim_end_matches([' ', '\t']).ends_with('\n')) {
        return ["db.", "show collections", "show dbs", "use "].iter().map(|w| item(w, "orden", "palabra", w)).collect();
    }
    Vec::new()
}

/// Guía de comandos de MongoDB (tarjetas propias: guia-comandos.json sólo trae SQL y Redis).
fn mongo_cards() -> Vec<Card> {
    let c = |n: &str, g: &str, s: &str, d: &str, e: &str, caution: &str, w: bool| Card {
        name: n.into(),
        group: g.into(),
        syntax: s.into(),
        desc: d.into(),
        example: e.into(),
        caution: caution.into(),
        key_type: String::new(),
        min: 0,
        max: -1,
        writes: w,
    };
    vec![
        c("find", "Consultar", "db.coleccion.find({filtro}, {proyección})", "Documentos que cumplen el filtro (en la tabla, con su JSON entero aparte).", "db.clientes.find({ciudad: \"Madrid\"}, {nombre: 1}).sort({alta: -1}).limit(20)", "", false),
        c("findOne", "Consultar", "db.coleccion.findOne({filtro})", "El primer documento que cumple el filtro.", "db.clientes.findOne({_id: ObjectId(\"507f1f77bcf86cd799439011\")})", "", false),
        c("sort / skip / limit", "Consultar", ".sort({campo: 1|-1}).skip(n).limit(n)", "Orden y paginación de un find.", "db.pedidos.find({}).sort({fecha: -1}).skip(20).limit(10)", "Los skip grandes son lentos: mejor filtrar por el último valor visto.", false),
        c("countDocuments", "Consultar", "db.coleccion.countDocuments({filtro})", "Cuenta exacta de los documentos que cumplen el filtro.", "db.clientes.countDocuments({activo: true})", "", false),
        c("estimatedDocumentCount", "Consultar", "db.coleccion.estimatedDocumentCount()", "Recuento rápido por los metadatos (sin filtro).", "db.logs.estimatedDocumentCount()", "", false),
        c("distinct", "Consultar", "db.coleccion.distinct(\"campo\", {filtro})", "Valores distintos de un campo.", "db.clientes.distinct(\"ciudad\")", "", false),
        c("Fechas e identificadores", "Consultar", "ObjectId(\"…\") · ISODate(\"2026-01-31\") · NumberLong(…) · /regex/i", "Tipos del shell que se entienden en los filtros (se pasan a JSON extendido).", "db.pedidos.find({fecha: {$gte: ISODate(\"2026-01-01\")}, nota: /urgente/i})", "", false),
        c("$gt $gte $lt $lte $ne $in", "Operadores", "{campo: {$gt: valor}}", "Comparaciones en los filtros.", "db.productos.find({precio: {$gte: 10, $lt: 50}, estado: {$in: [\"nuevo\", \"usado\"]}})", "", false),
        c("$and $or $not $exists", "Operadores", "{$or: [{…}, {…}]}", "Combinar condiciones y comprobar si un campo existe.", "db.clientes.find({$or: [{ciudad: \"Madrid\"}, {vip: true}], email: {$exists: true}})", "", false),
        c("aggregate", "Agregación", "db.coleccion.aggregate([{$match}, {$group}, {$sort}…])", "Tubería de etapas: filtrar, agrupar, ordenar, unir…", "db.pedidos.aggregate([{$match: {estado: \"pagado\"}}, {$group: {_id: \"$cliente\", total: {$sum: \"$importe\"}}}, {$sort: {total: -1}}])", "", false),
        c("$lookup", "Agregación", "{$lookup: {from, localField, foreignField, as}}", "Une con otra colección (como un LEFT JOIN).", "db.pedidos.aggregate([{$lookup: {from: \"clientes\", localField: \"cliente\", foreignField: \"_id\", as: \"c\"}}])", "", false),
        c("$out / $merge", "Agregación", "{$out: \"coleccion\"}", "Escribe el resultado de la tubería en otra colección.", "db.pedidos.aggregate([{$group: {_id: \"$mes\", n: {$sum: 1}}}, {$out: \"resumen\"}])", "$out sustituye la colección de destino entera: pide confirmación.", true),
        c("insertOne", "Escribir", "db.coleccion.insertOne({documento})", "Inserta un documento (sin _id, se le pone un ObjectId).", "db.clientes.insertOne({nombre: \"Ana\", alta: ISODate(\"2026-01-31\")})", "Pide confirmación.", true),
        c("insertMany", "Escribir", "db.coleccion.insertMany([{…}, {…}])", "Inserta varios documentos de una vez.", "db.clientes.insertMany([{nombre: \"Ana\"}, {nombre: \"Luis\"}])", "Pide confirmación.", true),
        c("updateOne / updateMany", "Escribir", "db.coleccion.updateOne({filtro}, {$set: {…}}, {upsert: true})", "Cambia campos de uno o de todos los documentos que cumplen el filtro.", "db.clientes.updateMany({ciudad: \"Bilbo\"}, {$set: {ciudad: \"Bilbao\"}})", "Con el filtro vacío cambia TODOS los documentos.", true),
        c("replaceOne", "Escribir", "db.coleccion.replaceOne({filtro}, {documento})", "Sustituye un documento entero (menos el _id).", "db.config.replaceOne({_id: \"app\"}, {tema: \"oscuro\"})", "Pide confirmación.", true),
        c("deleteOne / deleteMany", "Escribir", "db.coleccion.deleteMany({filtro})", "Borra uno o todos los documentos que cumplen el filtro.", "db.sesiones.deleteMany({caduca: {$lt: ISODate(\"2026-01-01\")}})", "deleteMany({}) borra TODOS los documentos.", true),
        c("getIndexes", "Índices", "db.coleccion.getIndexes()", "Índices de la colección (también en el árbol).", "db.clientes.getIndexes()", "", false),
        c("createIndex", "Índices", "db.coleccion.createIndex({campo: 1}, {unique: true, name: \"…\"})", "Crea un índice (1 ascendente, -1 descendente).", "db.clientes.createIndex({email: 1}, {unique: true})", "En colecciones grandes carga el servidor mientras se construye.", true),
        c("dropIndex", "Índices", "db.coleccion.dropIndex(\"nombre\")", "Borra un índice.", "db.clientes.dropIndex(\"email_1\")", "", true),
        c("explain", "Índices", "db.coleccion.find({…}).explain()", "Plan de la consulta sin ejecutarla (queryPlanner): COLLSCAN = recorre la colección entera.", "db.clientes.find({email: \"a@b.c\"}).explain()", "", false),
        c("Comando JSON", "Administración", "{\"comando\": 1} · db.runCommand({…}) · db.adminCommand({…})", "Manda un comando de base de datos tal cual.", "{\"ping\": 1}", "Los que no son de sólo lectura piden confirmación.", false),
        c("show dbs / show collections", "Administración", "show dbs · show collections", "Lista las bases o las colecciones de la base actual.", "show collections", "", false),
        c("use", "Administración", "use <base>", "Cambia de base para las órdenes siguientes de la consola.", "use ventas", "", false),
        c("drop", "Administración", "db.coleccion.drop()", "Borra la colección entera con sus índices.", "db.temporal.drop()", "Irreversible: pide confirmación.", true),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn esquema() {
        let t = |n: &str, cols: &[&str]| Table {
            schema: "public".into(),
            name: n.into(),
            cols: cols.iter().enumerate().map(|(i, c)| Col { name: (*c).into(), ty: "int".into(), pk: i == 0, fk: false }).collect(),
            rows: 3,
        };
        set_schema(Schema {
            dialect: Dialect::Postgres,
            tables: vec![t("clientes", &["id", "nombre", "ciudad", "email"]), t("cuentas", &["id", "cliente_id", "saldo"])],
            keys: [("sesion:1".to_string(), "hash".to_string())].into(),
            live: true,
        });
    }

    fn msgs(t: &str, d: Dialect) -> Vec<String> {
        lint(t, d).into_iter().map(|d| d.message).collect()
    }

    #[test]
    fn linter() {
        let coma = lint("SELECT a, FROM t;", Dialect::Postgres);
        assert!(coma.iter().any(|d| d.message.starts_with("Sobra esta coma")), "{coma:?}");
        assert!(!lint("SELECT a, b FROM t;", Dialect::Postgres).iter().any(|d| d.message.starts_with("Sobra")));
        esquema();
        let m = msgs("SELECT nombre FORM clientes;", Dialect::Postgres);
        assert!(m.iter().any(|x| x.contains("¿Quisiste decir FROM?")), "{m:?}");
        let m = msgs("SELECT c.nombr FROM clientes c;", Dialect::Postgres);
        assert!(m.iter().any(|x| x.contains("no tiene la columna «nombr»") && x.contains("nombre")), "{m:?}");
        let m = msgs("SELECT * FROM clientess;", Dialect::Postgres);
        assert!(m.iter().any(|x| x.contains("«clientess» no existe") && x.contains("clientes")), "{m:?}");
        let m = msgs("DELETE FROM cuentas;", Dialect::Postgres);
        assert!(m.iter().any(|x| x.contains("TODAS las filas")), "{m:?}");
        let m = msgs("SELECT id FROM clientes WHERE email = NULL;", Dialect::Postgres);
        assert!(m.iter().any(|x| x.contains("IS NULL")), "{m:?}");
        let m = msgs("SELECT id FROM clientes WHERE ciudad = \"Madrid\";", Dialect::Postgres);
        assert!(m.iter().any(|x| x.contains("comillas simples")), "{m:?}");
        let m = msgs("SELECT id FROM clientes WHERE ciudad = 'Madrid'\nSELECT 1;", Dialect::Postgres);
        assert!(m.iter().any(|x| x.contains("Falta «;»")), "{m:?}");
        let m = msgs("SELECT (id FROM clientes;", Dialect::Postgres);
        assert!(m.iter().any(|x| x.contains("Falta cerrar este paréntesis")), "{m:?}");
        let m = msgs("SELECT 'sin cerrar FROM clientes;", Dialect::Postgres);
        assert!(m.iter().any(|x| x.contains("comilla")), "{m:?}");
        // lo correcto no da errores
        let ok = "SELECT c.nombre, SUM(cu.saldo) AS total FROM clientes c JOIN cuentas cu ON cu.cliente_id = c.id GROUP BY c.nombre ORDER BY total DESC;\n\
                  WITH ricos AS (SELECT * FROM cuentas WHERE saldo > 1000) SELECT id FROM ricos;\n\
                  CREATE TABLE nueva (id INT PRIMARY KEY, referencia TEXT);\nINSERT INTO nueva (id, referencia) VALUES (1, 'x');";
        let e: Vec<_> = lint(ok, Dialect::Postgres).into_iter().filter(|d| d.severity <= 2).collect();
        assert!(e.is_empty(), "{e:?}");
        // MySQL: REFERENCES en la columna
        let m = msgs("CREATE TABLE m (id INT PRIMARY KEY, cuenta_id INT REFERENCES cuentas(id));", Dialect::MySql);
        assert!(m.iter().any(|x| x.contains("MySQL ignora")), "{m:?}");
        let m = msgs("CREATE TABLE m (id INT PRIMARY KEY, cuenta_id INT, FOREIGN KEY (cuenta_id) REFERENCES cuentas(id));", Dialect::MySql);
        assert!(!m.iter().any(|x| x.contains("MySQL ignora")), "{m:?}");
    }

    #[test]
    fn redis() {
        esquema();
        let m = msgs("GTE clave\nHGET sesion:1\nLPUSH sesion:1 x\nGET a", Dialect::Redis);
        assert!(m.iter().any(|x| x.contains("¿Quisiste decir GET?")), "{m:?}");
        assert!(m.iter().any(|x| x.contains("HGET lleva 2")), "{m:?}");
        assert!(m.iter().any(|x| x.contains("WRONGTYPE")), "{m:?}");
        assert_eq!(statements("SET a 1\n# comentario\n\n  GET a  \n", Dialect::Redis).len(), 2);
    }

    #[test]
    fn sentencias() {
        let t = "SELECT 1; -- a;b\nSELECT 'x;y';\nDELIMITER //\nCREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END //\nDELIMITER ;\nSELECT $$a;b$$;";
        let s = statements(t, Dialect::MySql);
        let parts: Vec<&str> = s.iter().map(|(a, b)| &t[*a..*b]).collect();
        assert_eq!(parts, ["SELECT 1", "SELECT 'x;y'", "CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END", "SELECT $$a;b$$"]);
        let pg = "\\dt\nSELECT 1;";
        assert_eq!(statements(pg, Dialect::Postgres).len(), 2);
        assert_eq!(statement_at("SELECT 1;\nSELECT 2;", Dialect::Postgres, 12), Some((10, 18)));
    }

    #[test]
    fn completado() {
        esquema();
        let labels = |t: &str| complete(t, t.len(), Dialect::Postgres).iter().map(|v| v["label"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        let l = labels("SELECT c. FROM clientes c");
        assert!(labels("SELECT * FROM cli").contains(&"clientes".to_string()));
        let t = "SELECT c.n FROM clientes c";
        let v = complete(t, 10, Dialect::Postgres);
        assert!(v.iter().any(|x| x["label"] == "nombre"), "{l:?}");
        assert!(labels("sel").contains(&"select".to_string()));
        assert!(complete("SELECT 'cli", 11, Dialect::Postgres).is_empty());
        let r = complete("HGET ", 5, Dialect::Redis);
        assert!(r.iter().any(|x| x["label"] == "sesion:1"));
        assert!(guide().cards["postgres"].len() > 200 && guide().cards["redis"].len() > 90);
    }

    #[test]
    fn mongo() {
        assert!(handles("a/b.mongodb") && handles("x.MONGODB.js") && !handles("x.js"));
        assert_eq!(dialect_for("q.mongodb.js"), Dialect::Mongo);
        let t = "// comentario\ndb.clientes.find({ciudad: \"Madrid\"})\n  .sort({nombre: 1})\n\ndb.clientes.insertOne({\n  nombre: \"Ana;Eva\",\n\n  ciudad: 'X'\n}); db.c.countDocuments({})\ndb.d.find()\nshow collections\n{\"ping\": 1}";
        let s: Vec<&str> = statements(t, Dialect::Mongo).into_iter().map(|(a, b)| &t[a..b]).collect();
        assert_eq!(s.len(), 6, "{s:?}");
        assert!(s[0].starts_with("db.clientes.find") && s[0].ends_with(".sort({nombre: 1})"), "el encadenado en otra línea sigue siendo la misma orden");
        assert!(s[1].contains("Ana;Eva") && s[1].ends_with("})") && s[1].contains("ciudad: 'X'"), "ni el ; de un texto ni la línea en blanco dentro de llaves parten");
        assert_eq!(s[2], "db.c.countDocuments({})");
        assert_eq!((s[3], s[4], s[5]), ("db.d.find()", "show collections", "{\"ping\": 1}"));
        assert_eq!(statement_at(t, Dialect::Mongo, t.find("insertOne").unwrap()).map(|(a, b)| &t[a..b]), Some(s[1]));
        let m: Vec<String> = lint("db.c.fnd({})\n\nSELECT 1\n\ndb.c.find({a: 1)\n\ndb.c.find({}).limit(3)", Dialect::Mongo).into_iter().map(|d| d.message).collect();
        assert_eq!(m.len(), 3, "{m:?}");
        assert!(m[0].contains("find") && m[1].contains("No es una orden") && m[2].contains("mal emparejado"));
        esquema();
        let l = |t: &str| complete(t, t.len(), Dialect::Mongo).iter().map(|v| v["label"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert!(l("db.").contains(&"clientes".to_string()) && l("db.").contains(&"runCommand".to_string()));
        assert!(l("db.clientes.ins").contains(&"insertOne".to_string()));
        assert!(l("db.c.find({edad: {$g").contains(&"$gt".to_string()));
        assert!(l("db.c.find({ñ: 1}) db.").contains(&"clientes".to_string()), "sin cortar caracteres UTF-8");
        assert!(cards(Dialect::Mongo).len() > 20 && guide().groups_mongo.iter().all(|g| cards(Dialect::Mongo).iter().any(|c| &c.group == g)));
    }
}
