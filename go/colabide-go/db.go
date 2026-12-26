package main

// Gestor de bases de datos (Fase 10, punto 5): PostgreSQL, MySQL/MariaDB, SQLite, Redis y MongoDB
// (MongoDB en dbmongo.go).
//
// Las conexiones son personales: la UI guarda el catálogo y las contraseñas (llavero del
// sistema) y aquí sólo se abren. Nada de esto se reenvía a la sala.
//
// Cada sesión tiene una conexión fija (la consola y los scripts comparten BEGIN/COMMIT,
// search_path, variables…) y un pequeño grupo aparte para la edición interactiva, que va
// siempre en su propia transacción y exige que cada cambio toque exactamente una fila.
// Lo destructivo (DROP, TRUNCATE, UPDATE/DELETE sin WHERE, FLUSHALL…) pide confirmación.

import (
	"context"
	"database/sql"
	"database/sql/driver"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"slices"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"
	"unicode/utf8"

	"github.com/go-sql-driver/mysql"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/stdlib"
	"github.com/redis/go-redis/v9"
	_ "modernc.org/sqlite"
)

const (
	dbMaxSessions = 8
	dbMaxRows     = 5000
	dbDefRows     = 500
	dbMaxCell     = 4000
	dbMaxOps      = 1000
)

type dbSess struct {
	kind  string // postgres | mysql | sqlite | redis | mongo
	label string
	ro    bool
	db    *sql.DB
	conn  *sql.Conn
	rdb   *redis.Client
	mg    *mongoSess // MongoDB (dbmongo.go)
	run   sync.Mutex // una sentencia a la vez en la conexión fija

	cmu    sync.Mutex
	cancel context.CancelFunc
}

var (
	dbMu    sync.Mutex
	dbSess_ = map[string]*dbSess{}
	dbSeq   int
)

type dbOpenParams struct {
	Kind     string
	Host     string
	Port     int
	User     string
	Password string
	Database string
	File     string
	ReadOnly bool   `json:"read_only"`
	SSL      string // "" (preferir) | require | disable  (MongoDB: require = TLS)
	Label    string
	AuthDB   string `json:"auth_db"` // MongoDB: base de autenticación
	URI      string // MongoDB: mongodb:// o mongodb+srv:// (sin contraseña; si la trae, se separa)
}

func dbGet(sid string) (*dbSess, error) {
	dbMu.Lock()
	defer dbMu.Unlock()
	s := dbSess_[sid]
	if s == nil {
		return nil, errors.New("la conexión ya no está abierta")
	}
	return s, nil
}

func dbOpen(p dbOpenParams) (string, error) {
	dbMu.Lock()
	n := len(dbSess_)
	dbMu.Unlock()
	if n >= dbMaxSessions {
		return "", fmt.Errorf("como mucho %d conexiones abiertas a la vez", dbMaxSessions)
	}
	if p.Host == "" {
		p.Host = "127.0.0.1"
	}
	s := &dbSess{kind: p.Kind, ro: p.ReadOnly, label: p.Label}
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	switch p.Kind {
	case "postgres":
		if p.Port == 0 {
			p.Port = 5432
		}
		ssl := map[string]string{"require": "require", "disable": "disable"}[p.SSL]
		if ssl == "" {
			ssl = "prefer"
		}
		cfg, err := pgx.ParseConfig(fmt.Sprintf("host=%s port=%d sslmode=%s connect_timeout=10 default_query_exec_mode=simple_protocol",
			pgQuoteKV(p.Host), p.Port, ssl))
		if err != nil {
			return "", err
		}
		cfg.User, cfg.Password, cfg.Database = p.User, p.Password, p.Database
		if cfg.RuntimeParams == nil {
			cfg.RuntimeParams = map[string]string{}
		}
		cfg.RuntimeParams["application_name"] = "ColabIDE"
		if p.ReadOnly {
			cfg.RuntimeParams["default_transaction_read_only"] = "on"
		}
		s.db = stdlib.OpenDB(*cfg)
	case "mysql":
		if p.Port == 0 {
			p.Port = 3306
		}
		cfg := mysql.NewConfig()
		cfg.User, cfg.Passwd, cfg.DBName = p.User, p.Password, p.Database
		cfg.Net, cfg.Addr = "tcp", net.JoinHostPort(p.Host, strconv.Itoa(p.Port))
		cfg.Timeout, cfg.ReadTimeout, cfg.WriteTimeout = 10*time.Second, 0, 60*time.Second
		cfg.AllowNativePasswords = true
		cfg.ClientFoundRows = true // UPDATE cuenta las filas encontradas, no sólo las cambiadas
		cfg.Collation = "utf8mb4_unicode_ci"
		cfg.Params = map[string]string{}
		if p.ReadOnly {
			cfg.Params["transaction_read_only"] = "1"
		}
		switch p.SSL {
		case "require":
			cfg.TLSConfig = "true"
		case "disable", "":
			cfg.TLSConfig = "preferred"
			if p.SSL == "disable" {
				cfg.TLSConfig = "false"
			}
		}
		c, err := mysql.NewConnector(cfg)
		if err != nil {
			return "", err
		}
		s.db = sql.OpenDB(c)
	case "sqlite":
		f := strings.TrimSpace(p.File)
		if strings.HasPrefix(f, "~/") {
			f = filepath.Join(os.Getenv("HOME"), f[2:])
		}
		if f == "" || strings.ContainsAny(f, "?#") {
			return "", errors.New("ruta de archivo SQLite no válida")
		}
		abs, err := filepath.Abs(f)
		if err != nil {
			return "", err
		}
		if _, err := os.Stat(abs); err != nil && p.ReadOnly {
			return "", errors.New("ese archivo no existe")
		}
		mode := "rwc"
		if p.ReadOnly {
			mode = "ro"
		}
		db, err := sql.Open("sqlite", "file:"+abs+"?mode="+mode+"&_pragma=foreign_keys(1)&_pragma=busy_timeout(5000)")
		if err != nil {
			return "", err
		}
		s.db = db
		if p.Label == "" {
			s.label = filepath.Base(abs)
		}
	case "redis":
		if p.Port == 0 {
			p.Port = 6379
		}
		dbn, _ := strconv.Atoi(strings.TrimSpace(p.Database))
		s.rdb = redis.NewClient(&redis.Options{Addr: net.JoinHostPort(p.Host, strconv.Itoa(p.Port)), Username: p.User, Password: p.Password,
			DB: dbn, DialTimeout: 10 * time.Second, ReadTimeout: 60 * time.Second, PoolSize: 2, Protocol: 2})
		if err := s.rdb.Ping(ctx).Err(); err != nil {
			s.rdb.Close()
			return "", dbErr(err)
		}
	case "mongo":
		if err := mongoOpen(ctx, s, p); err != nil {
			return "", err
		}
	default:
		return "", errors.New("tipo de base de datos desconocido")
	}
	if s.db != nil {
		s.db.SetMaxOpenConns(3)
		s.db.SetConnMaxIdleTime(5 * time.Minute)
		c, err := s.db.Conn(ctx)
		if err != nil {
			s.db.Close()
			return "", dbErr(err)
		}
		if err := c.PingContext(ctx); err != nil {
			c.Close()
			s.db.Close()
			return "", dbErr(err)
		}
		s.conn = c
	}
	dbMu.Lock()
	dbSeq++
	sid := "db" + strconv.Itoa(dbSeq)
	dbSess_[sid] = s
	dbMu.Unlock()
	return sid, nil
}

func pgQuoteKV(v string) string {
	return "'" + strings.NewReplacer("\\", "\\\\", "'", "\\'").Replace(v) + "'"
}

func dbClose(sid string) {
	dbMu.Lock()
	s := dbSess_[sid]
	delete(dbSess_, sid)
	dbMu.Unlock()
	if s == nil {
		return
	}
	s.stop()
	if s.conn != nil {
		s.conn.Close()
	}
	if s.db != nil {
		s.db.Close()
	}
	if s.rdb != nil {
		s.rdb.Close()
	}
	mongoClose(s)
}

func dbCloseAll() {
	dbMu.Lock()
	ids := make([]string, 0, len(dbSess_))
	for k := range dbSess_ {
		ids = append(ids, k)
	}
	dbMu.Unlock()
	for _, id := range ids {
		dbClose(id)
	}
}

func (s *dbSess) stop() {
	s.cmu.Lock()
	if s.cancel != nil {
		s.cancel()
	}
	s.cmu.Unlock()
}

// begin: contexto cancelable para la sentencia en curso.
func (s *dbSess) begin(timeout time.Duration) (context.Context, func()) {
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	s.cmu.Lock()
	s.cancel = cancel
	s.cmu.Unlock()
	return ctx, func() {
		s.cmu.Lock()
		s.cancel = nil
		s.cmu.Unlock()
		cancel()
	}
}

// dbErr: errores de los drivers más legibles (sin la contraseña, que nunca va en ellos).
func dbErr(err error) error {
	if err == nil {
		return nil
	}
	m := err.Error()
	switch {
	case errors.Is(err, context.Canceled):
		return errors.New("cancelado")
	case errors.Is(err, context.DeadlineExceeded):
		return errors.New("tiempo agotado")
	case strings.Contains(m, "connection refused"):
		return errors.New("no hay nadie escuchando en ese puerto (¿está arrancada la base de datos?)")
	case strings.Contains(m, "no such host"):
		return errors.New("no encuentro ese servidor (revisa el nombre)")
	}
	return err
}

// ---------------------------------------------------------------- análisis de sentencias

// dbScrub: la sentencia sin comentarios ni literales, en mayúsculas (para mirar palabras clave).
func dbScrub(s string) string {
	var b strings.Builder
	for i := 0; i < len(s); i++ {
		c := s[i]
		switch {
		case c == '-' && i+1 < len(s) && s[i+1] == '-', c == '#':
			for i < len(s) && s[i] != '\n' {
				i++
			}
			b.WriteByte(' ')
		case c == '/' && i+1 < len(s) && s[i+1] == '*':
			j := strings.Index(s[i+2:], "*/")
			if j < 0 {
				i = len(s)
			} else {
				i += j + 3
			}
			b.WriteByte(' ')
		case c == '\'' || c == '"' || c == '`':
			j := i + 1
			for j < len(s) && s[j] != c {
				if s[j] == '\\' && c != '`' {
					j++
				}
				j++
			}
			i = j
			b.WriteString(" _ ")
		case c == '$' && dbDollarTag(s[i:]) != "":
			tag := dbDollarTag(s[i:])
			j := strings.Index(s[i+len(tag):], tag)
			if j < 0 {
				i = len(s)
			} else {
				i += len(tag) + j + len(tag) - 1
			}
			b.WriteString(" _ ")
		default:
			b.WriteByte(c)
		}
	}
	return strings.ToUpper(b.String())
}

// dbDollarTag: «$$» o «$etiqueta$» al principio de s (cadenas de PostgreSQL); "" si no.
func dbDollarTag(s string) string {
	if len(s) < 2 || s[0] != '$' {
		return ""
	}
	for j := 1; j < len(s); j++ {
		c := s[j]
		if c == '$' {
			return s[:j+1]
		}
		if !(c == '_' || c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || j > 1 && c >= '0' && c <= '9') {
			return ""
		}
	}
	return ""
}

// dbTopWords: como dbWords, pero sólo lo que está fuera de paréntesis (sin subconsultas).
func dbTopWords(s string) []string {
	sc := dbScrub(s)
	var b strings.Builder
	depth := 0
	for _, r := range sc {
		switch {
		case r == '(':
			depth++
			b.WriteByte(' ')
		case r == ')':
			depth = max(0, depth-1)
			b.WriteByte(' ')
		case depth == 0:
			b.WriteRune(r)
		}
	}
	return strings.FieldsFunc(b.String(), func(r rune) bool {
		return !(r == '_' || r >= 'A' && r <= 'Z' || r >= '0' && r <= '9' || r > 127)
	})
}

// dbMulti: ¿lleva más de una sentencia? (un «;» fuera de textos y comentarios).
func dbMulti(stmt string) bool {
	return strings.Contains(strings.TrimRight(strings.TrimSpace(dbScrub(stmt)), "; \t\n"), ";")
}

// dbROBlock: en sólo lectura (PostgreSQL/MySQL), lo que podría desactivarla o colar escrituras.
// No es una garantía total: para eso, un usuario de la base con permisos sólo de lectura.
func dbROBlock(stmt string) string {
	up := strings.ToUpper(stmt)
	if strings.Contains(up, "READ_ONLY") || strings.Contains(up, "READ-ONLY") {
		return "no se puede tocar el modo sólo lectura desde una conexión de sólo lectura"
	}
	w := dbWords(stmt)
	for i, x := range w {
		if x == "READ" && i+1 < len(w) && w[i+1] == "WRITE" {
			return "READ WRITE no está permitido en una conexión de sólo lectura"
		}
		if x == "SET_CONFIG" {
			return "set_config no está permitido en una conexión de sólo lectura"
		}
	}
	if len(w) > 0 {
		switch w[0] {
		case "DO", "PREPARE", "EXECUTE", "CALL", "LOAD", "COPY", "HANDLER":
			return w[0] + " no está permitido en una conexión de sólo lectura"
		}
	}
	return ""
}

func dbWords(s string) []string {
	return strings.FieldsFunc(dbScrub(s), func(r rune) bool {
		return !(r == '_' || r >= 'A' && r <= 'Z' || r >= '0' && r <= '9' || r > 127)
	})
}

func dbHas(w []string, x string) bool {
	for _, v := range w {
		if v == x {
			return true
		}
	}
	return false
}

// dbDanger: por qué esta sentencia merece una confirmación ("" si no).
func dbDanger(kind, stmt string) string {
	if kind == "mongo" {
		return mongoDanger(stmt)
	}
	w := dbWords(stmt)
	if len(w) == 0 {
		return ""
	}
	if kind == "redis" {
		switch w[0] {
		case "FLUSHALL", "FLUSHDB":
			return "borra TODAS las claves"
		case "SHUTDOWN":
			return "apaga el servidor Redis"
		case "DEBUG":
			return "DEBUG puede colgar o reiniciar el servidor"
		case "CONFIG":
			if len(w) > 1 && (w[1] == "SET" || w[1] == "RESETSTAT" || w[1] == "REWRITE") {
				return "cambia la configuración del servidor"
			}
		case "SCRIPT", "FUNCTION":
			if len(w) > 1 && (w[1] == "FLUSH" || w[1] == "DELETE") {
				return "borra scripts o funciones guardados en el servidor"
			}
		case "CLIENT":
			if len(w) > 1 && w[1] == "KILL" {
				return "corta conexiones de otros clientes"
			}
		case "ACL":
			if len(w) > 1 && (w[1] == "DELUSER" || w[1] == "SETUSER") {
				return "cambia usuarios y permisos"
			}
		case "SWAPDB":
			return "intercambia bases enteras"
		case "REPLICAOF", "SLAVEOF", "FAILOVER":
			return "cambia la replicación del servidor"
		case "MODULE":
			if len(w) > 1 && w[1] == "UNLOAD" {
				return "descarga un módulo del servidor"
			}
		case "CLUSTER":
			if len(w) > 1 && (w[1] == "RESET" || w[1] == "FAILOVER" || w[1] == "FORGET") {
				return "cambia el clúster"
			}
		}
		return ""
	}
	top := dbTopWords(stmt)
	first := w[0]
	if first == "CREATE" && len(w) > 2 && w[1] == "OR" && w[2] == "REPLACE" {
		return "sustituye la definición que ya exista con ese nombre"
	}
	if first == "WITH" { // WITH … DELETE/UPDATE
		for _, x := range w {
			if x == "DELETE" || x == "UPDATE" {
				first = x
				break
			}
		}
	}
	switch first {
	case "DROP":
		return "borra un objeto entero (" + strings.Join(w[1:min(3, len(w))], " ") + ")"
	case "TRUNCATE":
		return "vacía la tabla entera"
	case "DELETE", "UPDATE":
		// El WHERE tiene que ser de la sentencia, no de una subconsulta.
		if !dbHas(top, "WHERE") {
			return first + " sin WHERE afecta a TODAS las filas"
		}
	case "ALTER":
		if dbHas(w, "DROP") {
			return "quita columnas o restricciones"
		}
		if dbHas(w, "RENAME") {
			return "renombra: lo que use el nombre viejo dejará de funcionar"
		}
	case "RENAME":
		return "renombra: lo que use el nombre viejo dejará de funcionar"
	case "GRANT", "REVOKE":
		return "cambia permisos de usuarios"
	case "DO", "CALL":
		return "ejecuta código en el servidor (puede cambiar datos)"
	}
	return ""
}

func dbReturnsRows(stmt string) bool {
	w := dbWords(stmt)
	if len(w) == 0 {
		return false
	}
	switch w[0] {
	case "SELECT", "WITH", "SHOW", "EXPLAIN", "DESCRIBE", "DESC", "PRAGMA", "VALUES", "TABLE", "CALL", "CHECK", "ANALYZE", "OPTIMIZE", "REPAIR", "HELP":
		return true
	}
	return dbHas(w, "RETURNING")
}

// ---------------------------------------------------------------- valores

func dbCell(v any) any {
	clip := func(s string) string {
		if len(s) <= dbMaxCell {
			return s
		}
		cut := dbMaxCell
		for cut > 0 && !utf8.RuneStart(s[cut]) {
			cut--
		}
		return s[:cut] + "…"
	}
	switch x := v.(type) {
	case nil:
		return nil
	case []byte:
		if utf8.Valid(x) {
			return clip(string(x))
		}
		n := min(len(x), 64)
		more := ""
		if len(x) > n {
			more = fmt.Sprintf("… (%d bytes)", len(x))
		}
		return "\\x" + hex.EncodeToString(x[:n]) + more
	case string:
		return clip(x)
	case time.Time:
		if x.Hour() == 0 && x.Minute() == 0 && x.Second() == 0 && x.Nanosecond() == 0 && x.Location() == time.UTC {
			return x.Format("2006-01-02")
		}
		return x.Format("2006-01-02 15:04:05.999999 -07:00")
	case bool:
		return strconv.FormatBool(x)
	case int64:
		return strconv.FormatInt(x, 10)
	case float64:
		return strconv.FormatFloat(x, 'g', -1, 64)
	case map[string]any, []any:
		b, _ := json.Marshal(x)
		return clip(string(b))
	}
	return clip(fmt.Sprint(v))
}

type dbResult struct {
	Columns   []string `json:"columns"`
	Types     []string `json:"types"`
	Rows      [][]any  `json:"rows"`
	Affected  int64    `json:"affected"`
	HasRows   bool     `json:"has_rows"`
	Truncated bool     `json:"truncated"`
	Ms        int64    `json:"ms"`
	Text      string   `json:"text,omitempty"`
	Summary   string   `json:"summary,omitempty"` // EXPLAIN: coste y peso
	Confirm   string   `json:"confirm,omitempty"`
	Error     string   `json:"error,omitempty"`
	Docs      []string `json:"docs,omitempty"` // MongoDB: cada documento entero (JSON sangrado) para la vista JSON
}

func dbScan(rows *sql.Rows, max int) (*dbResult, error) {
	defer rows.Close()
	r := &dbResult{HasRows: true, Rows: [][]any{}}
	cols, err := rows.Columns()
	if err != nil {
		return nil, err
	}
	r.Columns = cols
	if ct, err := rows.ColumnTypes(); err == nil {
		for _, t := range ct {
			r.Types = append(r.Types, strings.ToLower(t.DatabaseTypeName()))
		}
	}
	vals := make([]any, len(cols))
	ptrs := make([]any, len(cols))
	for i := range vals {
		ptrs[i] = &vals[i]
	}
	for rows.Next() {
		if len(r.Rows) >= max {
			r.Truncated = true
			break
		}
		if err := rows.Scan(ptrs...); err != nil {
			return nil, err
		}
		row := make([]any, len(cols))
		for i, v := range vals {
			row[i] = dbCell(v)
		}
		r.Rows = append(r.Rows, row)
	}
	if !r.Truncated {
		if err := rows.Err(); err != nil {
			return nil, err
		}
	}
	return r, nil
}

// ---------------------------------------------------------------- ejecutar

type dbQueryParams struct {
	SID     string
	SQL     string
	MaxRows int `json:"max_rows"`
	Confirm bool
	Timeout int // segundos
}

func dbQuery(p dbQueryParams) (*dbResult, error) {
	s, err := dbGet(p.SID)
	if err != nil {
		return nil, err
	}
	stmt := strings.TrimSpace(p.SQL)
	stmt = strings.TrimSpace(strings.TrimSuffix(stmt, ";"))
	if stmt == "" {
		return &dbResult{}, nil
	}
	if s.kind != "redis" && s.kind != "mysql" && s.kind != "mongo" && dbMulti(stmt) {
		// PostgreSQL (protocolo simple) y SQLite ejecutarían todas: se saltaría la confirmación.
		return &dbResult{Error: "una sentencia cada vez (el editor ya separa el script por «;»)"}, nil
	}
	if s.ro && s.kind != "redis" && s.kind != "sqlite" && s.kind != "mongo" {
		if why := dbROBlock(stmt); why != "" {
			return &dbResult{Error: why}, nil
		}
	}
	if s.ro && s.kind == "mongo" {
		if why := mongoROBlock(stmt); why != "" {
			return &dbResult{Error: why}, nil
		}
	}
	if why := dbDanger(s.kind, stmt); why != "" && !p.Confirm {
		return &dbResult{Confirm: why}, nil
	}
	max := p.MaxRows
	if max <= 0 {
		max = dbDefRows
	}
	max = min(max, dbMaxRows)
	to := time.Duration(p.Timeout) * time.Second
	if to <= 0 || to > time.Hour {
		to = 5 * time.Minute
	}
	s.run.Lock()
	defer s.run.Unlock()
	ctx, done := s.begin(to)
	defer done()
	t0 := time.Now()
	var r *dbResult
	if s.db != nil {
		if e := s.alive(ctx); e != nil {
			return &dbResult{Error: dbErr(e).Error(), Ms: time.Since(t0).Milliseconds()}, nil
		}
	}
	for try := 0; ; try++ {
		r, err = s.exec(ctx, stmt, max)
		// ErrBadConn: el driver no llegó a mandar nada, así que repetir no ejecuta dos veces.
		if err == nil || try > 0 || !errors.Is(err, driver.ErrBadConn) || s.db == nil {
			break
		}
		if e := s.renew(ctx); e != nil {
			break
		}
	}
	if err != nil && s.db != nil && (errors.Is(err, driver.ErrBadConn) || errors.Is(err, mysql.ErrInvalidConn)) {
		// La siguiente consulta ya va por una conexión nueva.
		_ = s.renew(context.Background())
	}
	if err != nil {
		if s.kind == "mongo" {
			err = mongoErr(err)
		}
		return &dbResult{Error: dbErr(err).Error(), Ms: time.Since(t0).Milliseconds()}, nil
	}
	r.Ms = time.Since(t0).Milliseconds()
	return r, nil
}

// alive comprueba la conexión fija y, si el servidor la cerró (tiempo de inactividad, reinicio,
// una consulta cancelada…), abre otra.
func (s *dbSess) alive(ctx context.Context) error {
	pctx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	if s.conn != nil && s.conn.PingContext(pctx) == nil {
		return nil
	}
	return s.renew(ctx)
}

func (s *dbSess) renew(ctx context.Context) error {
	if s.conn != nil {
		s.conn.Close()
		s.conn = nil
	}
	cctx, cancel := context.WithTimeout(ctx, 20*time.Second)
	defer cancel()
	c, err := s.db.Conn(cctx)
	if err != nil {
		return err
	}
	if err := c.PingContext(cctx); err != nil {
		c.Close()
		return err
	}
	s.conn = c
	return nil
}

func (s *dbSess) exec(ctx context.Context, stmt string, max int) (r *dbResult, err error) {
	if s.kind == "redis" {
		return dbRedis(ctx, s, stmt, max)
	}
	if s.kind == "mongo" {
		return dbMongo(ctx, s, stmt, max)
	}
	if dbReturnsRows(stmt) {
		var rows *sql.Rows
		rows, err = s.conn.QueryContext(ctx, stmt)
		if err == nil {
			r, err = dbScan(rows, max)
		}
	} else {
		var res sql.Result
		res, err = s.conn.ExecContext(ctx, stmt)
		if err == nil {
			r = &dbResult{}
			r.Affected, _ = res.RowsAffected()
		}
	}
	return r, err
}

// ---------------------------------------------------------------- Redis

// Comandos que escriben (para el modo sólo lectura).
var redisWrites = map[string]bool{}

func init() {
	for _, c := range strings.Fields(`SET SETNX SETEX PSETEX MSET MSETNX APPEND INCR INCRBY INCRBYFLOAT DECR DECRBY GETSET GETDEL GETEX SETRANGE
		DEL UNLINK RENAME RENAMENX EXPIRE PEXPIRE EXPIREAT PEXPIREAT PERSIST COPY MOVE RESTORE MIGRATE SORT
		HSET HSETNX HMSET HDEL HINCRBY HINCRBYFLOAT LPUSH RPUSH LPUSHX RPUSHX LPOP RPOP LSET LREM LINSERT LTRIM LMOVE BLMOVE RPOPLPUSH BRPOPLPUSH BLPOP BRPOP LMPOP BLMPOP
		SADD SREM SPOP SMOVE SINTERSTORE SUNIONSTORE SDIFFSTORE ZADD ZINCRBY ZREM ZREMRANGEBYRANK ZREMRANGEBYSCORE ZREMRANGEBYLEX ZPOPMIN ZPOPMAX BZPOPMIN BZPOPMAX ZUNIONSTORE ZINTERSTORE ZDIFFSTORE ZRANGESTORE ZMPOP BZMPOP
		XADD XDEL XTRIM XGROUP XACK XCLAIM XAUTOCLAIM XSETID PFADD PFMERGE GEOADD SETBIT BITOP BITFIELD
		FLUSHDB FLUSHALL SWAPDB PUBLISH EVAL EVALSHA FCALL FUNCTION SCRIPT CONFIG SHUTDOWN DEBUG SAVE BGSAVE BGREWRITEAOF REPLICAOF SLAVEOF MODULE ACL CLIENT`) {
		redisWrites[c] = true
	}
}

// Órdenes de lectura (lista blanca del modo sólo lectura; lo demás se rechaza).
var redisReads = map[string]bool{}

// Órdenes con subórdenes: sólo estas subórdenes son de lectura.
var redisReadSubs = map[string]string{
	"CLIENT": "LIST INFO GETNAME ID", "CONFIG": "GET", "SLOWLOG": "GET LEN", "ACL": "WHOAMI LIST USERS CAT",
	"FUNCTION": "LIST STATS", "SCRIPT": "EXISTS", "MEMORY": "USAGE STATS DOCTOR", "OBJECT": "ENCODING FREQ IDLETIME REFCOUNT",
	"XINFO": "STREAM GROUPS CONSUMERS", "COMMAND": "COUNT DOCS INFO LIST GETKEYS", "LATENCY": "LATEST HISTORY DOCTOR",
	"MODULE": "LIST", "CLUSTER": "INFO NODES SLOTS SHARDS KEYSLOT", "PUBSUB": "CHANNELS NUMSUB NUMPAT",
}

func init() {
	for _, c := range strings.Fields(`GET MGET GETRANGE SUBSTR STRLEN LCS EXISTS TYPE TTL PTTL EXPIRETIME PEXPIRETIME KEYS SCAN RANDOMKEY DBSIZE DUMP
		HGET HMGET HGETALL HKEYS HVALS HLEN HEXISTS HSTRLEN HSCAN HRANDFIELD HTTL HPTTL
		LRANGE LINDEX LLEN LPOS SMEMBERS SISMEMBER SMISMEMBER SCARD SSCAN SRANDMEMBER SINTER SUNION SDIFF SINTERCARD
		ZRANGE ZRANGEBYSCORE ZRANGEBYLEX ZREVRANGE ZREVRANGEBYSCORE ZREVRANGEBYLEX ZRANK ZREVRANK ZSCORE ZMSCORE ZCARD ZCOUNT ZLEXCOUNT ZSCAN ZRANDMEMBER ZINTER ZUNION ZDIFF ZINTERCARD
		XRANGE XREVRANGE XLEN XREAD XPENDING PFCOUNT GEOPOS GEODIST GEOHASH GEORADIUS_RO GEORADIUSBYMEMBER_RO GEOSEARCH
		GETBIT BITCOUNT BITPOS BITFIELD_RO SORT_RO EVAL_RO EVALSHA_RO FCALL_RO INFO PING ECHO TIME LASTSAVE ROLE LOLWUT`) {
		redisReads[c] = true
	}
}

func redisReadOnlyOK(args []string) bool {
	cmd := strings.ToUpper(args[0])
	if redisReads[cmd] {
		// XREAD con GROUP sería XREADGROUP (deja mensajes pendientes): XREAD a secas no escribe.
		return true
	}
	if subs, ok := redisReadSubs[cmd]; ok && len(args) > 1 {
		return slices.Contains(strings.Fields(subs), strings.ToUpper(args[1]))
	}
	return false
}

// redisArgs: parte una línea como redis-cli (comillas simples y dobles, escapes en las dobles).
func redisArgs(line string) ([]string, error) {
	var out []string
	var cur strings.Builder
	in, quote := false, byte(0)
	for i := 0; i < len(line); i++ {
		c := line[i]
		switch {
		case quote != 0:
			if c == '\\' && quote == '"' && i+1 < len(line) {
				i++
				switch line[i] {
				case 'n':
					cur.WriteByte('\n')
				case 't':
					cur.WriteByte('\t')
				case 'r':
					cur.WriteByte('\r')
				default:
					cur.WriteByte(line[i])
				}
			} else if c == quote {
				quote = 0
			} else {
				cur.WriteByte(c)
			}
		case c == '"' || c == '\'':
			quote, in = c, true
		case c == ' ' || c == '\t' || c == '\n' || c == '\r':
			if in {
				out = append(out, cur.String())
				cur.Reset()
				in = false
			}
		default:
			cur.WriteByte(c)
			in = true
		}
	}
	if quote != 0 {
		return nil, errors.New("falta cerrar unas comillas")
	}
	if in {
		out = append(out, cur.String())
	}
	return out, nil
}

func dbRedis(ctx context.Context, s *dbSess, line string, max int) (*dbResult, error) {
	args, err := redisArgs(line)
	if err != nil || len(args) == 0 {
		return nil, err
	}
	cmd := strings.ToUpper(args[0])
	if s.ro && !redisReadOnlyOK(args) {
		return nil, fmt.Errorf("conexión en sólo lectura: %s no está entre las órdenes de sólo lectura", cmd)
	}
	switch cmd {
	case "MONITOR", "SUBSCRIBE", "PSUBSCRIBE", "SSUBSCRIBE", "SYNC", "PSYNC":
		return nil, fmt.Errorf("%s no termina nunca: no se puede usar desde aquí", cmd)
	case "SELECT":
		return nil, errors.New("para cambiar de base, edita la conexión (campo Base de datos)")
	}
	ia := make([]any, len(args))
	for i, a := range args {
		ia[i] = a
	}
	v, err := s.rdb.Do(ctx, ia...).Result()
	if err == redis.Nil {
		return &dbResult{Text: "(nil)"}, nil
	}
	if err != nil {
		return nil, err
	}
	r := &dbResult{Text: redisFmt(v, "", max)}
	if cmd == "HGETALL" || cmd == "CONFIG" {
		if l, ok := v.([]any); ok && len(l)%2 == 0 {
			r.HasRows, r.Columns, r.Rows = true, []string{"campo", "valor"}, [][]any{}
			for i := 0; i+1 < len(l) && len(r.Rows) < max; i += 2 {
				r.Rows = append(r.Rows, []any{dbCell(l[i]), dbCell(l[i+1])})
			}
		}
	}
	return r, nil
}

func redisFmt(v any, ind string, max int) string {
	switch x := v.(type) {
	case nil:
		return "(nil)"
	case string:
		return strconv.Quote(dbCell(x).(string))
	case int64:
		return "(integer) " + strconv.FormatInt(x, 10)
	case []any:
		if len(x) == 0 {
			return "(empty array)"
		}
		var b strings.Builder
		for i, e := range x {
			if i >= max {
				fmt.Fprintf(&b, "%s… (%d más)\n", ind, len(x)-i)
				break
			}
			fmt.Fprintf(&b, "%s%d) %s\n", ind, i+1, strings.TrimPrefix(redisFmt(e, ind+"   ", max), ind+"   "))
		}
		return strings.TrimRight(b.String(), "\n")
	case map[any]any:
		return redisFmt(func() []any {
			var l []any
			for k, v := range x {
				l = append(l, k, v)
			}
			return l
		}(), ind, max)
	}
	return fmt.Sprint(v)
}

// ---------------------------------------------------------------- esquema

type dbColumn struct {
	Name     string `json:"name"`
	Type     string `json:"type"`
	Nullable bool   `json:"nullable"`
	PK       bool   `json:"pk"`
	Default  string `json:"default,omitempty"`
}
type dbFK struct {
	Name      string   `json:"name"`
	Cols      []string `json:"cols"`
	RefSchema string   `json:"ref_schema"`
	RefTable  string   `json:"ref_table"`
	RefCols   []string `json:"ref_cols"`
}
type dbIndex struct {
	Name   string `json:"name"`
	Def    string `json:"def"`
	Unique bool   `json:"unique"`
}
type dbTable struct {
	Schema  string     `json:"schema"`
	Name    string     `json:"name"`
	Kind    string     `json:"kind"` // table | view
	Rows    int64      `json:"rows"` // estimación (-1 = desconocida)
	Columns []dbColumn `json:"columns"`
	FKs     []dbFK     `json:"fks"`
	Indexes []dbIndex  `json:"indexes"`
}
type dbRedisKey struct {
	Key  string `json:"key"`
	Type string `json:"type"`
	TTL  int64  `json:"ttl"`
}

func split(s string) []string {
	if s == "" {
		return nil
	}
	return strings.Split(s, ",")
}

func dbSchema(sid string) (any, error) {
	s, err := dbGet(sid)
	if err != nil {
		return nil, err
	}
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	if s.kind == "redis" {
		return redisKeys(ctx, s, "*", 1000)
	}
	if s.kind == "mongo" {
		return mongoSchema(ctx, s)
	}
	tabs := map[string]*dbTable{}
	var order []string
	get := func(schema, name string) *dbTable {
		k := schema + "\x00" + name
		t := tabs[k]
		if t == nil {
			t = &dbTable{Schema: schema, Name: name, Kind: "table", Rows: -1, Columns: []dbColumn{}, FKs: []dbFK{}, Indexes: []dbIndex{}}
			tabs[k] = t
			order = append(order, k)
		}
		return t
	}
	q := func(query string, args []any, f func(sc func(...any) error) error) error {
		rows, err := s.db.QueryContext(ctx, query, args...)
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			if err := f(rows.Scan); err != nil {
				return err
			}
		}
		return rows.Err()
	}
	database := ""
	switch s.kind {
	case "postgres":
		_ = s.db.QueryRowContext(ctx, "SELECT current_database()").Scan(&database)
		err = q(`SELECT n.nspname, c.relname, c.relkind, a.attname, format_type(a.atttypid, a.atttypmod), NOT a.attnotnull,
			COALESCE(pg_get_expr(d.adbin, d.adrelid), ''), c.reltuples::bigint
			FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
			JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
			LEFT JOIN pg_attrdef d ON d.adrelid = c.oid AND d.adnum = a.attnum
			WHERE c.relkind IN ('r','v','m','p','f') AND n.nspname NOT IN ('pg_catalog','information_schema')
			  AND n.nspname NOT LIKE 'pg_toast%' AND n.nspname NOT LIKE 'pg_temp%'
			ORDER BY n.nspname, c.relname, a.attnum LIMIT 20000`, nil, func(sc func(...any) error) error {
			var sch, tn, kind, col, typ, def string
			var null bool
			var est int64
			if err := sc(&sch, &tn, &kind, &col, &typ, &null, &def, &est); err != nil {
				return err
			}
			t := get(sch, tn)
			if kind == "v" || kind == "m" {
				t.Kind = "view"
			}
			t.Rows = est
			t.Columns = append(t.Columns, dbColumn{Name: col, Type: typ, Nullable: null, Default: def})
			return nil
		})
		if err != nil {
			return nil, dbErr(err)
		}
		err = q(`SELECT n.nspname, c.relname, con.conname, con.contype::text,
			COALESCE((SELECT string_agg(a.attname, ',' ORDER BY k.i) FROM unnest(con.conkey) WITH ORDINALITY k(n, i)
				JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.n), ''),
			COALESCE(rn.nspname, ''), COALESCE(rc.relname, ''),
			COALESCE((SELECT string_agg(a.attname, ',' ORDER BY k.i) FROM unnest(con.confkey) WITH ORDINALITY k(n, i)
				JOIN pg_attribute a ON a.attrelid = con.confrelid AND a.attnum = k.n), '')
			FROM pg_constraint con JOIN pg_class c ON c.oid = con.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace
			LEFT JOIN pg_class rc ON rc.oid = con.confrelid LEFT JOIN pg_namespace rn ON rn.oid = rc.relnamespace
			WHERE con.contype IN ('p','f') AND n.nspname NOT IN ('pg_catalog','information_schema')`, nil, func(sc func(...any) error) error {
			var sch, tn, name, typ, cols, rs, rt, rcols string
			if err := sc(&sch, &tn, &name, &typ, &cols, &rs, &rt, &rcols); err != nil {
				return err
			}
			t := tabs[sch+"\x00"+tn]
			if t == nil {
				return nil
			}
			if typ == "p" {
				for _, c := range split(cols) {
					for i := range t.Columns {
						if t.Columns[i].Name == c {
							t.Columns[i].PK = true
						}
					}
				}
			} else {
				t.FKs = append(t.FKs, dbFK{Name: name, Cols: split(cols), RefSchema: rs, RefTable: rt, RefCols: split(rcols)})
			}
			return nil
		})
		if err != nil {
			return nil, dbErr(err)
		}
		err = q(`SELECT schemaname, tablename, indexname, indexdef FROM pg_indexes
			WHERE schemaname NOT IN ('pg_catalog','information_schema') LIMIT 5000`, nil, func(sc func(...any) error) error {
			var sch, tn, name, def string
			if err := sc(&sch, &tn, &name, &def); err != nil {
				return err
			}
			if t := tabs[sch+"\x00"+tn]; t != nil {
				t.Indexes = append(t.Indexes, dbIndex{Name: name, Def: def, Unique: strings.Contains(def, "UNIQUE")})
			}
			return nil
		})
	case "mysql":
		var dbn sql.NullString
		_ = s.db.QueryRowContext(ctx, "SELECT DATABASE()").Scan(&dbn)
		database = dbn.String
		if database == "" {
			var dbs []string
			_ = q("SHOW DATABASES", nil, func(sc func(...any) error) error {
				var n string
				err := sc(&n)
				dbs = append(dbs, n)
				return err
			})
			return map[string]any{"database": "", "databases": dbs, "tables": []any{}}, nil
		}
		err = q(`SELECT TABLE_NAME, TABLE_TYPE, IFNULL(TABLE_ROWS, -1) FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() ORDER BY TABLE_NAME`, nil,
			func(sc func(...any) error) error {
				var tn, typ string
				var n int64
				if err := sc(&tn, &typ, &n); err != nil {
					return err
				}
				t := get(database, tn)
				t.Rows = n
				if strings.Contains(typ, "VIEW") {
					t.Kind = "view"
				}
				return nil
			})
		if err != nil {
			return nil, dbErr(err)
		}
		err = q(`SELECT TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE = 'YES', IFNULL(COLUMN_DEFAULT, ''), COLUMN_KEY = 'PRI'
			FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() ORDER BY TABLE_NAME, ORDINAL_POSITION`, nil, func(sc func(...any) error) error {
			var tn, col, typ, def string
			var null, pk bool
			if err := sc(&tn, &col, &typ, &null, &def, &pk); err != nil {
				return err
			}
			t := get(database, tn)
			t.Columns = append(t.Columns, dbColumn{Name: col, Type: typ, Nullable: null, Default: def, PK: pk})
			return nil
		})
		if err != nil {
			return nil, dbErr(err)
		}
		err = q(`SELECT TABLE_NAME, CONSTRAINT_NAME, GROUP_CONCAT(COLUMN_NAME ORDER BY ORDINAL_POSITION),
			REFERENCED_TABLE_SCHEMA, REFERENCED_TABLE_NAME, GROUP_CONCAT(REFERENCED_COLUMN_NAME ORDER BY ORDINAL_POSITION)
			FROM information_schema.KEY_COLUMN_USAGE WHERE TABLE_SCHEMA = DATABASE() AND REFERENCED_TABLE_NAME IS NOT NULL
			GROUP BY TABLE_NAME, CONSTRAINT_NAME, REFERENCED_TABLE_SCHEMA, REFERENCED_TABLE_NAME`, nil, func(sc func(...any) error) error {
			var tn, name, cols, rs, rt, rcols string
			if err := sc(&tn, &name, &cols, &rs, &rt, &rcols); err != nil {
				return err
			}
			t := get(database, tn)
			t.FKs = append(t.FKs, dbFK{Name: name, Cols: split(cols), RefSchema: rs, RefTable: rt, RefCols: split(rcols)})
			return nil
		})
		if err != nil {
			return nil, dbErr(err)
		}
		err = q(`SELECT TABLE_NAME, INDEX_NAME, NON_UNIQUE = 0, GROUP_CONCAT(COLUMN_NAME ORDER BY SEQ_IN_INDEX)
			FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = DATABASE() GROUP BY TABLE_NAME, INDEX_NAME, NON_UNIQUE`, nil, func(sc func(...any) error) error {
			var tn, name, cols string
			var uniq bool
			if err := sc(&tn, &name, &uniq, &cols); err != nil {
				return err
			}
			t := get(database, tn)
			t.Indexes = append(t.Indexes, dbIndex{Name: name, Def: "(" + cols + ")", Unique: uniq})
			return nil
		})
	case "sqlite":
		database = s.label
		var names [][2]string
		err = q(`SELECT name, type FROM sqlite_master WHERE type IN ('table','view') AND name NOT LIKE 'sqlite_%' ORDER BY name`, nil,
			func(sc func(...any) error) error {
				var n, t string
				err := sc(&n, &t)
				names = append(names, [2]string{n, t})
				return err
			})
		if err != nil {
			return nil, dbErr(err)
		}
		for _, nt := range names {
			t := get("main", nt[0])
			t.Kind = nt[1]
			err = q(`SELECT name, type, "notnull", IFNULL(dflt_value, ''), pk FROM pragma_table_info(?)`, []any{nt[0]}, func(sc func(...any) error) error {
				var c dbColumn
				var nn, pk int
				if err := sc(&c.Name, &c.Type, &nn, &c.Default, &pk); err != nil {
					return err
				}
				c.Nullable, c.PK = nn == 0, pk > 0
				t.Columns = append(t.Columns, c)
				return nil
			})
			if err != nil {
				return nil, dbErr(err)
			}
			fks := map[int]*dbFK{}
			var ids []int
			_ = q(`SELECT id, "table", "from", IFNULL("to", '') FROM pragma_foreign_key_list(?) ORDER BY id, seq`, []any{nt[0]}, func(sc func(...any) error) error {
				var id int
				var rt, from, to string
				if err := sc(&id, &rt, &from, &to); err != nil {
					return err
				}
				f := fks[id]
				if f == nil {
					f = &dbFK{Name: fmt.Sprintf("fk_%d", id), RefSchema: "main", RefTable: rt}
					fks[id] = f
					ids = append(ids, id)
				}
				f.Cols = append(f.Cols, from)
				f.RefCols = append(f.RefCols, to)
				return nil
			})
			for _, id := range ids {
				t.FKs = append(t.FKs, *fks[id])
			}
			_ = q(`SELECT name, "unique" FROM pragma_index_list(?)`, []any{nt[0]}, func(sc func(...any) error) error {
				var ix dbIndex
				var u int
				if err := sc(&ix.Name, &u); err != nil {
					return err
				}
				ix.Unique = u == 1
				t.Indexes = append(t.Indexes, ix)
				return nil
			})
		}
		err = nil
	}
	if err != nil {
		return nil, dbErr(err)
	}
	out := make([]*dbTable, 0, len(order))
	for _, k := range order {
		out = append(out, tabs[k])
	}
	sort.SliceStable(out, func(i, j int) bool {
		if out[i].Schema != out[j].Schema {
			return out[i].Schema < out[j].Schema
		}
		return out[i].Name < out[j].Name
	})
	return map[string]any{"database": database, "kind": s.kind, "read_only": s.ro, "tables": out}, nil
}

func redisKeys(ctx context.Context, s *dbSess, match string, limit int) (any, error) {
	var keys []string
	var cur uint64
	for {
		ks, next, err := s.rdb.Scan(ctx, cur, match, 200).Result()
		if err != nil {
			return nil, dbErr(err)
		}
		keys = append(keys, ks...)
		cur = next
		if cur == 0 || len(keys) >= limit {
			break
		}
	}
	trunc := len(keys) > limit
	if trunc {
		keys = keys[:limit]
	}
	sort.Strings(keys)
	pipe := s.rdb.Pipeline()
	types := make([]*redis.StatusCmd, len(keys))
	ttls := make([]*redis.DurationCmd, len(keys))
	for i, k := range keys {
		types[i] = pipe.Type(ctx, k)
		ttls[i] = pipe.PTTL(ctx, k)
	}
	if len(keys) > 0 {
		_, _ = pipe.Exec(ctx)
	}
	out := make([]dbRedisKey, len(keys))
	for i, k := range keys {
		out[i] = dbRedisKey{Key: k, Type: types[i].Val(), TTL: -1}
		if d := ttls[i].Val(); d > 0 {
			out[i].TTL = d.Milliseconds() / 1000
		}
	}
	size, _ := s.rdb.DBSize(ctx).Result()
	return map[string]any{"kind": "redis", "keys": out, "dbsize": size, "truncated": trunc, "read_only": s.ro}, nil
}

// ---------------------------------------------------------------- ver y editar tablas

func (s *dbSess) quote(id string) string {
	if s.kind == "mysql" {
		return "`" + strings.ReplaceAll(id, "`", "``") + "`"
	}
	return `"` + strings.ReplaceAll(id, `"`, `""`) + `"`
}

func (s *dbSess) table(schema, name string) string {
	if schema == "" || s.kind == "sqlite" && schema == "main" {
		return s.quote(name)
	}
	return s.quote(schema) + "." + s.quote(name)
}

func (s *dbSess) ph(n int) string {
	if s.kind == "postgres" {
		return "$" + strconv.Itoa(n)
	}
	return "?"
}

type dbRowsParams struct {
	SID    string
	Schema string
	Table  string
	Key    string // Redis
	Offset int
	Limit  int
	Order  string
	Desc   bool
	Where  string
}

func dbRows(p dbRowsParams) (*dbResult, error) {
	s, err := dbGet(p.SID)
	if err != nil {
		return nil, err
	}
	lim := p.Limit
	if lim <= 0 || lim > 1000 {
		lim = 200
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	t0 := time.Now()
	if s.kind == "redis" {
		r, err := redisValue(ctx, s, p.Key, p.Offset, lim)
		if err != nil {
			return &dbResult{Error: dbErr(err).Error()}, nil
		}
		r.Ms = time.Since(t0).Milliseconds()
		return r, nil
	}
	if s.kind == "mongo" {
		r, err := mongoRows(ctx, s, p, lim)
		if err != nil {
			return &dbResult{Error: mongoErr(err).Error()}, nil
		}
		r.Ms = time.Since(t0).Milliseconds()
		return r, nil
	}
	q := "SELECT * FROM " + s.table(p.Schema, p.Table)
	if w := strings.TrimSpace(p.Where); w != "" {
		if strings.Contains(w, ";") {
			return &dbResult{Error: "el filtro no puede llevar ';'"}, nil
		}
		if s.ro {
			if why := dbROBlock("SELECT " + w); why != "" {
				return &dbResult{Error: why}, nil
			}
		}
		q += " WHERE (" + w + ")"
	}
	if p.Order != "" {
		q += " ORDER BY " + s.quote(p.Order)
		if p.Desc {
			q += " DESC"
		}
	}
	q += fmt.Sprintf(" LIMIT %d OFFSET %d", lim+1, max(0, p.Offset))
	rows, err := s.db.QueryContext(ctx, q)
	if err != nil {
		return &dbResult{Error: dbErr(err).Error()}, nil
	}
	r, err := dbScan(rows, lim)
	if err != nil {
		return &dbResult{Error: dbErr(err).Error()}, nil
	}
	r.Ms = time.Since(t0).Milliseconds()
	return r, nil
}

func redisValue(ctx context.Context, s *dbSess, key string, off, lim int) (*dbResult, error) {
	typ, err := s.rdb.Type(ctx, key).Result()
	if err != nil {
		return nil, err
	}
	r := &dbResult{HasRows: true, Rows: [][]any{}}
	add := func(cells ...any) {
		for i, c := range cells {
			cells[i] = dbCell(c)
		}
		r.Rows = append(r.Rows, cells)
	}
	switch typ {
	case "none":
		return nil, errors.New("la clave ya no existe")
	case "string":
		v, err := s.rdb.Get(ctx, key).Result()
		if err != nil {
			return nil, err
		}
		r.Columns = []string{"valor"}
		add(v)
	case "hash":
		r.Columns = []string{"campo", "valor"}
		m, err := s.rdb.HGetAll(ctx, key).Result()
		if err != nil {
			return nil, err
		}
		ks := make([]string, 0, len(m))
		for k := range m {
			ks = append(ks, k)
		}
		sort.Strings(ks)
		for i, k := range ks {
			if i < off {
				continue
			}
			if len(r.Rows) >= lim {
				r.Truncated = true
				break
			}
			add(k, m[k])
		}
	case "list":
		r.Columns = []string{"índice", "valor"}
		l, err := s.rdb.LRange(ctx, key, int64(off), int64(off+lim)).Result()
		if err != nil {
			return nil, err
		}
		for i, v := range l {
			if i >= lim {
				r.Truncated = true
				break
			}
			add(strconv.Itoa(off+i), v)
		}
	case "set":
		r.Columns = []string{"miembro"}
		l, _, err := s.rdb.SScan(ctx, key, 0, "*", int64(lim+1)).Result()
		if err != nil {
			return nil, err
		}
		sort.Strings(l)
		for i, v := range l {
			if i >= lim {
				r.Truncated = true
				break
			}
			add(v)
		}
	case "zset":
		r.Columns = []string{"miembro", "puntuación"}
		l, err := s.rdb.ZRangeWithScores(ctx, key, int64(off), int64(off+lim)).Result()
		if err != nil {
			return nil, err
		}
		for i, z := range l {
			if i >= lim {
				r.Truncated = true
				break
			}
			add(fmt.Sprint(z.Member), strconv.FormatFloat(z.Score, 'g', -1, 64))
		}
	case "stream":
		r.Columns = []string{"id", "campos"}
		l, err := s.rdb.XRangeN(ctx, key, "-", "+", int64(lim+1)).Result()
		if err != nil {
			return nil, err
		}
		for i, m := range l {
			if i >= lim {
				r.Truncated = true
				break
			}
			b, _ := json.Marshal(m.Values)
			add(m.ID, string(b))
		}
	default:
		r.Columns = []string{"tipo"}
		add(typ)
	}
	return r, nil
}

type dbOp struct {
	Op     string         `json:"op"` // update | insert | delete
	Key    map[string]any `json:"key"`
	Values map[string]any `json:"values"`
}

type dbEditParams struct {
	SID    string
	Schema string
	Table  string
	Ops    []dbOp
}

func keysSorted(m map[string]any) []string {
	ks := make([]string, 0, len(m))
	for k := range m {
		ks = append(ks, k)
	}
	sort.Strings(ks)
	return ks
}

// dbEdit aplica los cambios del editor de tablas en una sola transacción: o todos o ninguno.
func dbEdit(p dbEditParams) (map[string]any, error) {
	s, err := dbGet(p.SID)
	if err != nil {
		return nil, err
	}
	if s.kind == "redis" {
		return nil, errors.New("en Redis se edita con comandos (consola)")
	}
	if s.kind == "mongo" {
		return nil, errors.New("en MongoDB se edita con órdenes en la consola (updateOne, insertOne…)")
	}
	if s.ro {
		return nil, errors.New("la conexión es de sólo lectura")
	}
	if len(p.Ops) == 0 {
		return map[string]any{"applied": 0}, nil
	}
	if len(p.Ops) > dbMaxOps {
		return nil, fmt.Errorf("demasiados cambios de golpe (máx. %d)", dbMaxOps)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return nil, dbErr(err)
	}
	defer tx.Rollback()
	tbl := s.table(p.Schema, p.Table)
	where := func(key map[string]any, n int, args []any) (string, []any, error) {
		if len(key) == 0 {
			return "", nil, errors.New("la tabla no tiene clave primaria: no se puede editar fila a fila")
		}
		var parts []string
		for _, k := range keysSorted(key) {
			if key[k] == nil {
				parts = append(parts, s.quote(k)+" IS NULL")
				continue
			}
			n++
			parts = append(parts, s.quote(k)+" = "+s.ph(n))
			args = append(args, key[k])
		}
		return " WHERE " + strings.Join(parts, " AND "), args, nil
	}
	for i, op := range p.Ops {
		var q string
		var args []any
		switch op.Op {
		case "update":
			if len(op.Values) == 0 {
				continue
			}
			var sets []string
			for _, k := range keysSorted(op.Values) {
				args = append(args, op.Values[k])
				sets = append(sets, s.quote(k)+" = "+s.ph(len(args)))
			}
			w, a, err := where(op.Key, len(args), args)
			if err != nil {
				return nil, err
			}
			q, args = "UPDATE "+tbl+" SET "+strings.Join(sets, ", ")+w, a
		case "delete":
			w, a, err := where(op.Key, 0, nil)
			if err != nil {
				return nil, err
			}
			q, args = "DELETE FROM "+tbl+w, a
		case "insert":
			if len(op.Values) == 0 {
				if s.kind == "mysql" {
					q = "INSERT INTO " + tbl + " () VALUES ()"
				} else {
					q = "INSERT INTO " + tbl + " DEFAULT VALUES"
				}
				break
			}
			var cols, phs []string
			for _, k := range keysSorted(op.Values) {
				args = append(args, op.Values[k])
				cols = append(cols, s.quote(k))
				phs = append(phs, s.ph(len(args)))
			}
			q = "INSERT INTO " + tbl + " (" + strings.Join(cols, ", ") + ") VALUES (" + strings.Join(phs, ", ") + ")"
		default:
			return nil, fmt.Errorf("operación desconocida %q", op.Op)
		}
		res, err := tx.ExecContext(ctx, q, args...)
		if err != nil {
			return nil, fmt.Errorf("cambio %d: %v (no se ha guardado nada)", i+1, dbErr(err))
		}
		if op.Op != "insert" {
			if n, err := res.RowsAffected(); err == nil && n != 1 {
				return nil, fmt.Errorf("cambio %d: afectaría a %d filas en vez de 1 (¿la cambió otro?). No se ha guardado nada", i+1, n)
			}
		}
	}
	if err := tx.Commit(); err != nil {
		return nil, dbErr(err)
	}
	return map[string]any{"applied": len(p.Ops)}, nil
}

// ---------------------------------------------------------------- detectar en contenedores

// dbDetect propone conexiones a las bases de datos que corren en contenedores con puerto publicado.
func dbDetect(ctx context.Context) ([]map[string]any, error) {
	rows, err := ctrList(ctx)
	if err != nil {
		return nil, err
	}
	var out []map[string]any
	for _, r := range rows {
		if r.State != "running" {
			continue
		}
		img := strings.ToLower(r.Image)
		var kind string
		var inner int
		switch {
		case strings.Contains(img, "postgres") || strings.Contains(img, "postgis"):
			kind, inner = "postgres", 5432
		case strings.Contains(img, "mysql") || strings.Contains(img, "mariadb") || strings.Contains(img, "percona"):
			kind, inner = "mysql", 3306
		case strings.Contains(img, "redis") || strings.Contains(img, "valkey") || strings.Contains(img, "keydb"):
			kind, inner = "redis", 6379
		case strings.Contains(img, "mongo") && !strings.Contains(img, "express"):
			kind, inner = "mongo", 27017
		default:
			continue
		}
		port := 0
		for _, p := range strings.Fields(r.Ports) {
			pub, priv, ok := strings.Cut(p, "→")
			if !ok || priv != strconv.Itoa(inner) {
				continue
			}
			if i := strings.LastIndex(pub, ":"); i >= 0 {
				pub = pub[i+1:]
			}
			port, _ = strconv.Atoi(pub)
		}
		if port == 0 {
			continue
		}
		insp, err := ctrInspect(ctx, r.ID, false)
		env := map[string]string{}
		if m, ok := insp.(map[string]any); ok && err == nil {
			if l, ok := m["env"].([]string); ok {
				for _, kv := range l {
					k, v, _ := strings.Cut(kv, "=")
					env[k] = v
				}
			}
		}
		c := map[string]any{"name": r.Name, "kind": kind, "host": "127.0.0.1", "port": port, "container": r.Name}
		switch kind {
		case "postgres":
			c["user"] = firstNon(env["POSTGRES_USER"], "postgres")
			c["password"] = env["POSTGRES_PASSWORD"]
			c["database"] = firstNon(env["POSTGRES_DB"], env["POSTGRES_USER"], "postgres")
		case "mysql":
			if env["MYSQL_USER"] != "" || env["MARIADB_USER"] != "" {
				c["user"] = firstNon(env["MYSQL_USER"], env["MARIADB_USER"])
				c["password"] = firstNon(env["MYSQL_PASSWORD"], env["MARIADB_PASSWORD"])
			} else {
				c["user"] = "root"
				c["password"] = firstNon(env["MYSQL_ROOT_PASSWORD"], env["MARIADB_ROOT_PASSWORD"])
			}
			c["database"] = firstNon(env["MYSQL_DATABASE"], env["MARIADB_DATABASE"])
		case "redis":
			c["password"] = firstNon(env["REDIS_PASSWORD"])
		case "mongo":
			if u := env["MONGO_INITDB_ROOT_USERNAME"]; u != "" {
				c["user"], c["password"], c["auth_db"] = u, env["MONGO_INITDB_ROOT_PASSWORD"], "admin"
			}
			c["database"] = env["MONGO_INITDB_DATABASE"]
		}
		out = append(out, c)
	}
	return out, nil
}

func firstNon(v ...string) string {
	for _, x := range v {
		if x != "" {
			return x
		}
	}
	return ""
}

// ---------------------------------------------------------------- IPC

func (a *App) registerDB() {
	h := a.srv.Handle
	h("db.open", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p dbOpenParams
		if err := json.Unmarshal(raw, &p); err != nil {
			return nil, err
		}
		sid, err := dbOpen(p)
		if err != nil {
			return nil, dbErr(err)
		}
		return map[string]any{"sid": sid}, nil
	})
	h("db.close", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct{ SID string }
		_ = json.Unmarshal(raw, &p)
		dbClose(p.SID)
		return map[string]any{}, nil
	})
	h("db.cancel", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct{ SID string }
		_ = json.Unmarshal(raw, &p)
		if s, err := dbGet(p.SID); err == nil {
			s.stop()
		}
		return map[string]any{}, nil
	})
	h("db.query", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p dbQueryParams
		if err := json.Unmarshal(raw, &p); err != nil {
			return nil, err
		}
		return dbQuery(p)
	})
	h("db.explain", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p dbExplainParams
		if err := json.Unmarshal(raw, &p); err != nil {
			return nil, err
		}
		return dbExplain(p)
	})
	h("db.schema", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct{ SID string }
		_ = json.Unmarshal(raw, &p)
		return dbSchema(p.SID)
	})
	h("db.rows", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p dbRowsParams
		if err := json.Unmarshal(raw, &p); err != nil {
			return nil, err
		}
		return dbRows(p)
	})
	h("db.edit", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p dbEditParams
		if err := json.Unmarshal(raw, &p); err != nil {
			return nil, err
		}
		return dbEdit(p)
	})
	h("db.detect", func(ctx context.Context, _ json.RawMessage) (any, error) {
		l, err := dbDetect(ctx)
		if err != nil {
			return map[string]any{"items": []any{}, "error": err.Error()}, nil
		}
		return map[string]any{"items": l}, nil
	})
}
