package main

import (
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"
)

func TestDBPeligro(t *testing.T) {
	cases := map[string]string{
		"DELETE FROM t":                      "TODAS",
		"delete from t where id = 1":         "",
		"UPDATE t SET a = 'WHERE x'":         "TODAS", // el WHERE está dentro de un texto
		"update t set a=1 -- where id=1":     "TODAS", // y aquí en un comentario
		"DROP TABLE clientes":                "borra",
		"truncate cuentas":                   "vacía",
		"ALTER TABLE t DROP COLUMN x":        "quita",
		"ALTER TABLE t ADD COLUMN x int":     "",
		"WITH x AS (SELECT 1) DELETE FROM t": "TODAS",
		"SELECT * FROM t":                    "",
	}
	for q, want := range cases {
		got := dbDanger("postgres", q)
		if (want == "") != (got == "") || want != "" && !strings.Contains(got, want) {
			t.Errorf("%q: %q (quería %q)", q, got, want)
		}
	}
	if dbDanger("redis", "flushall") == "" || dbDanger("redis", "GET a") != "" {
		t.Error("redis")
	}
	a, err := redisArgs(`SET "con espacio" 'y \"más\"' "a\nb"`)
	if err != nil || len(a) != 4 || a[1] != "con espacio" || a[2] != `y \"más\"` || a[3] != "a\nb" {
		t.Errorf("redisArgs: %q %v", a, err)
	}
}

func TestDBSqlite(t *testing.T) {
	dir := t.TempDir()
	f := filepath.Join(dir, "banco.db")
	sid, err := dbOpen(dbOpenParams{Kind: "sqlite", File: f})
	if err != nil {
		t.Fatal(err)
	}
	defer dbClose(sid)
	run := func(q string, confirm bool) *dbResult {
		t.Helper()
		r, err := dbQuery(dbQueryParams{SID: sid, SQL: q, Confirm: confirm})
		if err != nil {
			t.Fatal(err)
		}
		return r
	}
	for _, q := range []string{
		"CREATE TABLE clientes (id INTEGER PRIMARY KEY, nombre TEXT NOT NULL, ciudad TEXT)",
		"CREATE TABLE cuentas (id INTEGER PRIMARY KEY, cliente_id INTEGER NOT NULL REFERENCES clientes(id), saldo NUMERIC DEFAULT 0)",
		"CREATE INDEX idx_cuentas_cliente ON cuentas(cliente_id)",
		"INSERT INTO clientes (nombre, ciudad) VALUES ('Ana', 'Madrid'), ('Luis', NULL), ('Eva', 'Sevilla');",
		"INSERT INTO cuentas (cliente_id, saldo) VALUES (1, 100), (1, 50), (3, 7)",
	} {
		if r := run(q, false); r.Error != "" {
			t.Fatal(q, r.Error)
		}
	}
	r := run("SELECT c.nombre, SUM(cu.saldo) AS total FROM clientes c JOIN cuentas cu ON cu.cliente_id = c.id GROUP BY c.nombre ORDER BY total DESC", false)
	if r.Error != "" || len(r.Rows) != 2 || r.Rows[0][0] != "Ana" || r.Rows[0][1] != "150" {
		t.Fatalf("select: %+v", r)
	}
	if r := run("SELECT ciudad FROM clientes WHERE id = 2", false); r.Rows[0][0] != nil {
		t.Errorf("NULL debería ser null: %#v", r.Rows[0][0])
	}
	// lo peligroso pide confirmación y no se ejecuta sin ella
	if r := run("DELETE FROM cuentas", false); r.Confirm == "" {
		t.Error("DELETE sin WHERE no pidió confirmación")
	}
	if r := run("SELECT count(*) FROM cuentas", false); r.Rows[0][0] != "3" {
		t.Error("se borró sin confirmar")
	}
	// errores del motor llegan como texto
	if r := run("SELECT nada FROM clientes", false); !strings.Contains(r.Error, "nada") {
		t.Errorf("error: %+v", r)
	}
	// esquema
	sc, err := dbSchema(sid)
	if err != nil {
		t.Fatal(err)
	}
	tabs := sc.(map[string]any)["tables"].([]*dbTable)
	if len(tabs) != 2 || tabs[1].Name != "cuentas" || len(tabs[1].FKs) != 1 || tabs[1].FKs[0].RefTable != "clientes" || !tabs[0].Columns[0].PK || len(tabs[1].Indexes) != 1 {
		t.Fatalf("esquema: %+v %+v", tabs[0], tabs[1])
	}
	// ver filas
	rr, _ := dbRows(dbRowsParams{SID: sid, Table: "clientes", Order: "nombre", Limit: 2})
	if rr.Error != "" || len(rr.Rows) != 2 || !rr.Truncated || rr.Rows[0][1] != "Ana" {
		t.Fatalf("rows: %+v", rr)
	}
	// editar: todo o nada
	_, err = dbEdit(dbEditParams{SID: sid, Table: "clientes", Ops: []dbOp{
		{Op: "update", Key: map[string]any{"id": "1"}, Values: map[string]any{"ciudad": "Bilbao"}},
		{Op: "update", Key: map[string]any{"id": "99"}, Values: map[string]any{"ciudad": "X"}},
	}})
	if err == nil || !strings.Contains(err.Error(), "0 filas") {
		t.Fatalf("debería fallar entera: %v", err)
	}
	if r := run("SELECT ciudad FROM clientes WHERE id = 1", false); r.Rows[0][0] != "Madrid" {
		t.Fatal("el primer cambio no se deshizo")
	}
	res, err := dbEdit(dbEditParams{SID: sid, Table: "clientes", Ops: []dbOp{
		{Op: "update", Key: map[string]any{"id": "1"}, Values: map[string]any{"ciudad": "Bilbao"}},
		{Op: "insert", Values: map[string]any{"nombre": "O'Brien; DROP TABLE clientes", "ciudad": nil}},
		{Op: "delete", Key: map[string]any{"id": "2"}},
	}})
	if err != nil || res["applied"] != 3 {
		t.Fatal(res, err)
	}
	r = run("SELECT nombre, ciudad FROM clientes ORDER BY id", false)
	if len(r.Rows) != 3 || r.Rows[0][1] != "Bilbao" || r.Rows[2][0] != "O'Brien; DROP TABLE clientes" {
		t.Fatalf("tras editar: %+v", r.Rows)
	}
	// clave foránea respetada (PRAGMA foreign_keys)
	if _, err := dbEdit(dbEditParams{SID: sid, Table: "cuentas", Ops: []dbOp{{Op: "insert", Values: map[string]any{"cliente_id": "777"}}}}); err == nil {
		t.Error("la clave foránea no se comprobó")
	}
	// transacción a mano en la conexión fija (consola/script)
	run("BEGIN", false)
	run("UPDATE cuentas SET saldo = 0 WHERE id = 1", false)
	run("ROLLBACK", false)
	if r := run("SELECT saldo FROM cuentas WHERE id = 1", false); r.Rows[0][0] != "100" {
		t.Errorf("ROLLBACK: %+v", r.Rows)
	}
	dbClose(sid)
	// sólo lectura
	ro, err := dbOpen(dbOpenParams{Kind: "sqlite", File: f, ReadOnly: true})
	if err != nil {
		t.Fatal(err)
	}
	defer dbClose(ro)
	if r, _ := dbQuery(dbQueryParams{SID: ro, SQL: "INSERT INTO clientes (nombre) VALUES ('x')"}); r.Error == "" {
		t.Error("sólo lectura escribió")
	}
	if _, err := dbEdit(dbEditParams{SID: ro, Table: "clientes", Ops: []dbOp{{Op: "delete", Key: map[string]any{"id": 1}}}}); err == nil {
		t.Error("edit en sólo lectura")
	}
	if _, err := dbOpen(dbOpenParams{Kind: "sqlite", File: filepath.Join(dir, "no.db"), ReadOnly: true}); err == nil {
		t.Error("abrió un archivo que no existe en sólo lectura")
	}
}

// Contra servidores reales (contenedores de prueba): COLABIDE_DB_PG / _MY / _REDIS = "host:puerto:usuario:clave:base".
func TestDBServidores(t *testing.T) {
	for kind, env := range map[string]string{"postgres": "COLABIDE_DB_PG", "mysql": "COLABIDE_DB_MY", "redis": "COLABIDE_DB_REDIS"} {
		v := os.Getenv(env)
		if v == "" {
			continue
		}
		p := strings.SplitN(v, ":", 5)
		for len(p) < 5 {
			p = append(p, "")
		}
		port := 0
		for _, c := range p[1] {
			port = port*10 + int(c-'0')
		}
		t.Run(kind, func(t *testing.T) {
			sid, err := dbOpen(dbOpenParams{Kind: kind, Host: p[0], Port: port, User: p[2], Password: p[3], Database: p[4], SSL: "disable"})
			if err != nil {
				t.Fatal(err)
			}
			defer dbClose(sid)
			q := func(s string) *dbResult {
				r, err := dbQuery(dbQueryParams{SID: sid, SQL: s, Confirm: true})
				if err != nil || r.Error != "" {
					t.Fatalf("%s: %v %s", s, err, r.Error)
				}
				return r
			}
			if kind == "redis" {
				q("SET prueba:a 1")
				q("HSET prueba:h nombre Ana ciudad Madrid")
				if r := q("GET prueba:a"); r.Text != `"1"` {
					t.Errorf("GET: %q", r.Text)
				}
				sc, _ := dbSchema(sid)
				if n := len(sc.(map[string]any)["keys"].([]dbRedisKey)); n < 2 {
					t.Errorf("keys: %d", n)
				}
				rr, _ := dbRows(dbRowsParams{SID: sid, Key: "prueba:h"})
				if len(rr.Rows) != 2 || rr.Rows[0][0] != "ciudad" {
					t.Errorf("hash: %+v", rr)
				}
				q("DEL prueba:a prueba:h")
				return
			}
			q("DROP TABLE IF EXISTS zt_movimientos")
			q("DROP TABLE IF EXISTS zt_cuentas")
			serial := "SERIAL"
			if kind == "mysql" {
				serial = "INT AUTO_INCREMENT"
			}
			q("CREATE TABLE zt_cuentas (id " + serial + " PRIMARY KEY, titular VARCHAR(80) NOT NULL, saldo NUMERIC(12,2) NOT NULL DEFAULT 0, alta DATE)")
			q("CREATE TABLE zt_movimientos (id " + serial + " PRIMARY KEY, cuenta_id INT NOT NULL, importe NUMERIC(12,2), FOREIGN KEY (cuenta_id) REFERENCES zt_cuentas(id))")
			q("INSERT INTO zt_cuentas (titular, saldo, alta) VALUES ('Ana', 100.50, '2026-01-02'), ('Luis', 7, NULL)")
			r := q("SELECT titular, saldo, alta FROM zt_cuentas ORDER BY id")
			if r.Rows[0][1] != "100.50" || r.Rows[0][2] != "2026-01-02" || r.Rows[1][2] != nil {
				t.Errorf("tipos: %#v", r.Rows)
			}
			sc, err := dbSchema(sid)
			if err != nil {
				t.Fatal(err)
			}
			var mov *dbTable
			for _, tb := range sc.(map[string]any)["tables"].([]*dbTable) {
				if tb.Name == "zt_movimientos" {
					mov = tb
				}
			}
			if mov == nil || len(mov.FKs) != 1 || mov.FKs[0].RefTable != "zt_cuentas" || !mov.Columns[0].PK {
				t.Fatalf("esquema: %+v", mov)
			}
			res, err := dbEdit(dbEditParams{SID: sid, Schema: mov.Schema, Table: "zt_cuentas", Ops: []dbOp{
				{Op: "update", Key: map[string]any{"id": "1"}, Values: map[string]any{"saldo": "200", "alta": nil}},
				{Op: "insert", Values: map[string]any{"titular": "Eva", "saldo": "3.25"}},
			}})
			if err != nil {
				t.Fatal(res, err)
			}
			r = q("SELECT saldo, alta FROM zt_cuentas WHERE id = 1")
			if r.Rows[0][0] != "200.00" || r.Rows[0][1] != nil {
				t.Errorf("edit: %#v", r.Rows)
			}
			q("DROP TABLE zt_movimientos")
			q("DROP TABLE zt_cuentas")
		})
	}
}

func TestDBBlindaje(t *testing.T) {
	// Confirmaciones: el WHERE de una subconsulta no cuenta.
	for _, c := range []struct {
		kind, sql string
		want      bool
	}{
		{"postgres", "UPDATE t SET a = (SELECT b FROM c WHERE c.id = 1)", true},
		{"postgres", "DELETE FROM t USING (SELECT id FROM x WHERE y) s", true},
		{"postgres", "UPDATE t SET a = 1 WHERE id = (SELECT 1)", false},
		{"postgres", "WITH v AS (SELECT 1) DELETE FROM t", true},
		{"postgres", "CREATE OR REPLACE VIEW v AS SELECT 1", true},
		{"postgres", "DO $f$ BEGIN DELETE FROM t; END $f$", true},
		{"mysql", "RENAME TABLE a TO b", true},
		{"postgres", "GRANT SELECT ON t TO x", true},
		{"redis", "SCRIPT FLUSH", true},
		{"redis", "CLIENT KILL ID 4", true},
		{"redis", "CLIENT LIST", false},
	} {
		if got := dbDanger(c.kind, c.sql) != ""; got != c.want {
			t.Errorf("dbDanger(%q) = %v", c.sql, got)
		}
	}
	// Varias sentencias juntas.
	if !dbMulti("SELECT 1; DROP TABLE t") || dbMulti("SELECT ';' AS x;") || dbMulti("CREATE FUNCTION f() RETURNS int AS $body$ SELECT 1; $body$ LANGUAGE sql") {
		t.Error("dbMulti")
	}
	// Sólo lectura.
	for _, s := range []string{"SET default_transaction_read_only = off", "BEGIN READ WRITE", "SET SESSION transaction_read_only = 0",
		"SELECT set_config('default_transaction_read_only','off',false)", "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
		"PREPARE s FROM @q", "DO $$ BEGIN END $$", "START TRANSACTION READ WRITE"} {
		if dbROBlock(s) == "" {
			t.Errorf("dbROBlock no bloquea %q", s)
		}
	}
	if dbROBlock("SELECT * FROM t WHERE a = 1") != "" {
		t.Error("dbROBlock bloquea un SELECT normal")
	}
	for _, c := range []struct {
		line string
		ok   bool
	}{{"GET a", true}, {"HGETALL h", true}, {"CONFIG GET maxmemory", true}, {"CONFIG SET maxmemory 1", false},
		{"XREADGROUP GROUP g c STREAMS s >", false}, {"HSETEX h EX 10 FIELDS 1 a b", false}, {"JSON.SET k $ 1", false}, {"set a 1", false}} {
		a, _ := redisArgs(c.line)
		if redisReadOnlyOK(a) != c.ok {
			t.Errorf("redisReadOnlyOK(%q) != %v", c.line, c.ok)
		}
	}
}

func TestDBSoloLecturaServidor(t *testing.T) {
	for kind, env := range map[string]string{"postgres": "COLABIDE_DB_PG", "mysql": "COLABIDE_DB_MY"} {
		v := os.Getenv(env)
		if v == "" {
			t.Logf("%s: sin %s, se salta", kind, env)
			continue
		}
		f := strings.SplitN(v, ":", 5)
		port, _ := strconv.Atoi(f[1])
		sid, err := dbOpen(dbOpenParams{Kind: kind, Host: f[0], Port: port, User: f[2], Password: f[3], Database: f[4], ReadOnly: true, SSL: "disable"})
		if err != nil {
			t.Fatalf("%s: %v", kind, err)
		}
		q := func(s string) *dbResult {
			r, err := dbQuery(dbQueryParams{SID: sid, SQL: s, Confirm: true})
			if err != nil {
				t.Fatalf("%s %q: %v", kind, s, err)
			}
			return r
		}
		for _, s := range []string{"SET default_transaction_read_only = off", "SET SESSION transaction_read_only = 0", "START TRANSACTION READ WRITE",
			"SELECT set_config('default_transaction_read_only', 'off', false)", "SELECT 1; CREATE TABLE zt_x (a int)"} {
			if r := q(s); r.Error == "" {
				t.Errorf("%s: %q debería rechazarse en sólo lectura", kind, s)
			}
		}
		if r := q("CREATE TABLE zt_ro (a int)"); r.Error == "" {
			t.Errorf("%s: el servidor dejó crear una tabla en sólo lectura", kind)
			q("DROP TABLE zt_ro")
		}
		if r := q("SELECT 1"); r.Error != "" {
			t.Errorf("%s: un SELECT falla en sólo lectura: %s", kind, r.Error)
		}
		if r, _ := dbRows(dbRowsParams{SID: sid, Table: "cuentas", Where: "set_config('default_transaction_read_only','off',false) = ''"}); r == nil || !strings.Contains(r.Error, "sólo lectura") {
			t.Errorf("%s: el filtro de Datos deja tocar el modo sólo lectura", kind)
		}
		dbClose(sid)
	}
}

// Si el servidor cierra la conexión de la consola (inactividad, KILL…), la siguiente consulta
// abre otra en vez de quedarse en «driver: bad connection».
func TestDBReconecta(t *testing.T) {
	v := os.Getenv("COLABIDE_DB_MY")
	if v == "" {
		t.Skip("sin COLABIDE_DB_MY")
	}
	p := strings.SplitN(v, ":", 5)
	for len(p) < 5 {
		p = append(p, "")
	}
	port, _ := strconv.Atoi(p[1])
	sid, err := dbOpen(dbOpenParams{Kind: "mysql", Host: p[0], Port: port, User: p[2], Password: p[3], Database: p[4]})
	if err != nil {
		t.Fatal(err)
	}
	defer dbClose(sid)
	q := func(s string) *dbResult {
		r, err := dbQuery(dbQueryParams{SID: sid, SQL: s, Confirm: true})
		if err != nil {
			t.Fatal(err)
		}
		return r
	}
	r := q("SELECT CONNECTION_ID()")
	if r.Error != "" || len(r.Rows) != 1 {
		t.Fatalf("id: %+v", r)
	}
	id := fmt.Sprint(r.Rows[0][0])
	// otra sesión mata la de la consola
	sid2, err := dbOpen(dbOpenParams{Kind: "mysql", Host: p[0], Port: port, User: p[2], Password: p[3], Database: p[4]})
	if err != nil {
		t.Fatal(err)
	}
	if r, _ := dbQuery(dbQueryParams{SID: sid2, SQL: "KILL " + id, Confirm: true}); r.Error != "" {
		t.Fatalf("kill: %s", r.Error)
	}
	dbClose(sid2)
	time.Sleep(300 * time.Millisecond)
	for i := 0; i < 2; i++ {
		r = q("SELECT 1 AS uno")
		if r.Error != "" || len(r.Rows) != 1 {
			t.Fatalf("tras KILL (%d): %+v", i, r)
		}
	}
	if r := q("SELECT CONNECTION_ID()"); fmt.Sprint(r.Rows[0][0]) == id {
		t.Errorf("sigue la conexión muerta %s", id)
	}
	if r, _ := dbExplain(dbExplainParams{SID: sid, SQL: "SELECT 1"}); r != nil && strings.Contains(r.Error, "bad connection") {
		t.Errorf("explain: %s", r.Error)
	}
}
