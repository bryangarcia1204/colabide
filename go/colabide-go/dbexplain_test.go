package main

import (
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
)

func TestExplainPostgresJSON(t *testing.T) {
	raw := `[{"Plan":{"Node Type":"Hash Join","Join Type":"Inner","Startup Cost":1.1,"Total Cost":25000.5,"Plan Rows":5000,"Hash Cond":"(c.id = k.cliente_id)","Plans":[{"Node Type":"Seq Scan","Relation Name":"cuentas","Startup Cost":0,"Total Cost":20,"Plan Rows":5000},{"Node Type":"Index Scan","Relation Name":"clientes","Index Name":"clientes_pkey","Startup Cost":0,"Total Cost":8,"Plan Rows":1}]}}]`
	p, err := pgPlan(raw)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(p.Summary, "25000.50") || !strings.Contains(p.Summary, "pesada") {
		t.Errorf("resumen: %s", p.Summary)
	}
	if len(p.Lines) != 3 || !strings.Contains(p.Lines[1], "→ Seq Scan en cuentas") || !strings.Contains(p.Lines[2], "con índice clientes_pkey") {
		t.Errorf("líneas: %q", p.Lines)
	}
	if len(p.Hints) != 1 || !strings.Contains(p.Hints[0], "cuentas") {
		t.Errorf("avisos: %q", p.Hints)
	}
}

func TestExplainMySQLJSON(t *testing.T) {
	raw := `{"query_block":{"select_id":1,"cost_info":{"query_cost":"0.45"},"table":{"table_name":"clientes","access_type":"ALL","rows_examined_per_scan":2,"cost_info":{"read_cost":"0.25","eval_cost":"0.20"},"attached_condition":"(banco.clientes.id > 0)"}}}`
	p, err := myPlan(raw)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(p.Summary, "0.45") || !strings.Contains(p.Summary, "ligera") || len(p.Lines) != 1 || !strings.Contains(p.Lines[0], "lectura completa") {
		t.Errorf("%s %q", p.Summary, p.Lines)
	}
}

func TestExplainSqliteNoEjecuta(t *testing.T) {
	sid, err := dbOpen(dbOpenParams{Kind: "sqlite", File: filepath.Join(t.TempDir(), "x.db")})
	if err != nil {
		t.Fatal(err)
	}
	defer dbClose(sid)
	for _, q := range []string{"CREATE TABLE t (id INTEGER PRIMARY KEY, n TEXT)", "INSERT INTO t (n) VALUES ('a'), ('b')"} {
		if r, _ := dbQuery(dbQueryParams{SID: sid, SQL: q, Confirm: true}); r.Error != "" {
			t.Fatal(r.Error)
		}
	}
	r, _ := dbExplain(dbExplainParams{SID: sid, SQL: "SELECT * FROM t WHERE n = 'a'"})
	if r.Error != "" || !r.HasRows || !strings.Contains(r.Summary, "lectura") || len(r.Rows) < 1 {
		t.Fatalf("%+v", r)
	}
	// EXPLAIN de un DELETE no borra nada.
	if r, _ := dbExplain(dbExplainParams{SID: sid, SQL: "DELETE FROM t"}); r.Error != "" {
		t.Fatal(r.Error)
	}
	if r, _ := dbQuery(dbQueryParams{SID: sid, SQL: "SELECT count(*) FROM t"}); r.Rows[0][0] != "2" && r.Rows[0][0] != int64(2) {
		t.Errorf("EXPLAIN ejecutó el DELETE: %v", r.Rows)
	}
	if r, _ := dbExplain(dbExplainParams{SID: sid, SQL: "SELECT 1; DELETE FROM t"}); r.Error == "" {
		t.Error("dos sentencias deberían rechazarse")
	}
}

func TestExplainServidores(t *testing.T) {
	for kind, env := range map[string]string{"postgres": "COLABIDE_DB_PG", "mysql": "COLABIDE_DB_MY"} {
		v := os.Getenv(env)
		if v == "" {
			continue
		}
		f := strings.SplitN(v, ":", 5)
		port, _ := strconv.Atoi(f[1])
		sid, err := dbOpen(dbOpenParams{Kind: kind, Host: f[0], Port: port, User: f[2], Password: f[3], Database: f[4], SSL: "disable"})
		if err != nil {
			t.Fatalf("%s: %v", kind, err)
		}
		r, _ := dbExplain(dbExplainParams{SID: sid, SQL: "SELECT * FROM clientes WHERE id > 0"})
		dbClose(sid)
		if r.Error != "" || !strings.Contains(r.Summary, "Coste estimado") || len(r.Rows) == 0 {
			t.Errorf("%s: %+v", kind, r)
		}
		t.Logf("%s: %s | %v", kind, r.Summary, r.Rows)
	}
}
