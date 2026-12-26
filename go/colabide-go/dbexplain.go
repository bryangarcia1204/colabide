package main

import (
	"encoding/json"
	"fmt"
	"strings"
	"time"
)

// EXPLAIN: el «peso» de una consulta sin ejecutarla (nunca ANALYZE: no toca los datos, también
// vale para INSERT/UPDATE/DELETE). Devuelve el plan como filas de una columna y un resumen.

type dbExplainParams struct {
	SID string
	SQL string
}

type dbPlan struct {
	Summary string   // «Coste estimado 12,5 · ≈100 filas»
	Lines   []string // árbol del plan, sangrado
	Hints   []string // avisos: lectura completa de una tabla grande…
}

func dbExplain(p dbExplainParams) (*dbResult, error) {
	s, err := dbGet(p.SID)
	if err != nil {
		return nil, err
	}
	stmt := strings.TrimSpace(strings.TrimSuffix(strings.TrimSpace(p.SQL), ";"))
	switch {
	case stmt == "":
		return &dbResult{Error: "no hay sentencia: pon el cursor en una"}, nil
	case s.kind == "redis":
		return &dbResult{Error: "Redis no tiene EXPLAIN (sus comandos no tienen plan)"}, nil
	case s.kind == "mongo":
		return mongoExplain(s, stmt)
	case dbMulti(stmt):
		return &dbResult{Error: "una sentencia cada vez"}, nil
	}
	if w := dbTopWords(stmt); len(w) > 0 && w[0] == "EXPLAIN" {
		return &dbResult{Error: "ya es un EXPLAIN: ejecútalo con ▶"}, nil
	}
	s.run.Lock()
	defer s.run.Unlock()
	ctx, done := s.begin(time.Minute)
	defer done()
	t0 := time.Now()
	if e := s.alive(ctx); e != nil {
		return &dbResult{Error: dbErr(e).Error()}, nil
	}
	var plan dbPlan
	switch s.kind {
	case "postgres":
		var raw string
		if err = s.conn.QueryRowContext(ctx, "EXPLAIN (FORMAT JSON) "+stmt).Scan(&raw); err == nil {
			plan, err = pgPlan(raw)
		}
	case "mysql":
		var raw string
		if err = s.conn.QueryRowContext(ctx, "EXPLAIN FORMAT=JSON "+stmt).Scan(&raw); err == nil {
			plan, err = myPlan(raw)
		}
	case "sqlite":
		plan, err = litePlan(s, ctx, stmt)
	default:
		return &dbResult{Error: "EXPLAIN no disponible para " + s.kind}, nil
	}
	if err != nil {
		return &dbResult{Error: dbErr(err).Error(), Ms: time.Since(t0).Milliseconds()}, nil
	}
	r := &dbResult{Columns: []string{"Plan (sin ejecutar la consulta)"}, HasRows: true, Rows: [][]any{}, Ms: time.Since(t0).Milliseconds()}
	for _, l := range plan.Lines {
		r.Rows = append(r.Rows, []any{l})
	}
	for _, h := range plan.Hints {
		r.Rows = append(r.Rows, []any{"⚠ " + h})
	}
	r.Summary = plan.Summary
	return r, nil
}

func jnum(v any) float64 {
	switch x := v.(type) {
	case float64:
		return x
	case string:
		var f float64
		fmt.Sscan(x, &f)
		return f
	case json.Number:
		f, _ := x.Float64()
		return f
	}
	return 0
}

func jstr(v any) string {
	s, _ := v.(string)
	return s
}

// PostgreSQL: [{"Plan": {"Node Type": …, "Total Cost": …, "Plan Rows": …, "Plans": […]}}]
func pgPlan(raw string) (dbPlan, error) {
	var doc []map[string]any
	if err := json.Unmarshal([]byte(raw), &doc); err != nil || len(doc) == 0 {
		return dbPlan{}, fmt.Errorf("plan ilegible: %v", err)
	}
	root, _ := doc[0]["Plan"].(map[string]any)
	if root == nil {
		return dbPlan{}, fmt.Errorf("plan vacío")
	}
	var p dbPlan
	var walk func(n map[string]any, depth int)
	walk = func(n map[string]any, depth int) {
		what := jstr(n["Node Type"])
		if j := jstr(n["Join Type"]); j != "" && strings.Contains(what, "Join") || strings.Contains(what, "Loop") && j != "" {
			what += " (" + j + ")"
		}
		if t := jstr(n["Relation Name"]); t != "" {
			what += " en " + t
		}
		if i := jstr(n["Index Name"]); i != "" {
			what += " con índice " + i
		}
		line := fmt.Sprintf("%s%s · coste %.2f..%.2f · ≈%.0f filas", strings.Repeat("   ", depth)+map[bool]string{true: "→ ", false: ""}[depth > 0], what, jnum(n["Startup Cost"]), jnum(n["Total Cost"]), jnum(n["Plan Rows"]))
		for _, k := range []string{"Index Cond", "Filter", "Hash Cond", "Join Filter", "Sort Key"} {
			if v, ok := n[k]; ok {
				line += fmt.Sprintf(" · %s: %v", map[string]string{"Index Cond": "condición del índice", "Filter": "filtro", "Hash Cond": "unión por", "Join Filter": "filtro de unión", "Sort Key": "orden"}[k], v)
			}
		}
		p.Lines = append(p.Lines, line)
		if jstr(n["Node Type"]) == "Seq Scan" && jnum(n["Plan Rows"]) >= 1000 {
			p.Hints = append(p.Hints, fmt.Sprintf("lee entera la tabla %s (≈%.0f filas): un índice sobre las columnas del filtro la aligeraría", jstr(n["Relation Name"]), jnum(n["Plan Rows"])))
		}
		if kids, ok := n["Plans"].([]any); ok {
			for _, k := range kids {
				if m, ok := k.(map[string]any); ok {
					walk(m, depth+1)
				}
			}
		}
	}
	walk(root, 0)
	p.Summary = fmt.Sprintf("Coste estimado %.2f · ≈%.0f filas · %s (estimación del planificador, sin ejecutar)", jnum(root["Total Cost"]), jnum(root["Plan Rows"]), weight(jnum(root["Total Cost"])))
	return p, nil
}

// Peso orientativo según el coste del planificador.
func weight(cost float64) string {
	switch {
	case cost < 100:
		return "ligera"
	case cost < 10000:
		return "media"
	case cost < 1000000:
		return "pesada"
	}
	return "muy pesada"
}

var myAccess = map[string]string{
	"ALL": "lectura completa", "index": "recorre el índice entero", "range": "rango de índice", "ref": "por índice",
	"eq_ref": "por clave única", "const": "una fila (constante)", "system": "una fila", "fulltext": "texto completo",
}

// MySQL: {"query_block": {"cost_info": {"query_cost": "1.25"}, "table": {…} | "nested_loop": [{"table": …}]…}}
func myPlan(raw string) (dbPlan, error) {
	var doc map[string]any
	if err := json.Unmarshal([]byte(raw), &doc); err != nil {
		return dbPlan{}, fmt.Errorf("plan ilegible: %v", err)
	}
	qb, _ := doc["query_block"].(map[string]any)
	if qb == nil {
		return dbPlan{}, fmt.Errorf("plan vacío")
	}
	var p dbPlan
	total := 0.0
	var walk func(v any, depth int)
	walk = func(v any, depth int) {
		switch x := v.(type) {
		case map[string]any:
			if t, ok := x["table"].(map[string]any); ok {
				name, acc := jstr(t["table_name"]), jstr(t["access_type"])
				rows := jnum(t["rows_examined_per_scan"])
				line := fmt.Sprintf("%stabla %s · %s", strings.Repeat("   ", depth), name, firstNon(myAccess[acc], acc))
				if k := jstr(t["key"]); k != "" {
					line += " · índice " + k
				}
				line += fmt.Sprintf(" · ≈%.0f filas examinadas", rows)
				if ci, ok := t["cost_info"].(map[string]any); ok {
					line += fmt.Sprintf(" · coste %.2f", jnum(ci["read_cost"])+jnum(ci["eval_cost"]))
				}
				if c := jstr(t["attached_condition"]); c != "" {
					line += " · filtro: " + c
				}
				p.Lines = append(p.Lines, line)
				if acc == "ALL" && rows >= 1000 {
					p.Hints = append(p.Hints, fmt.Sprintf("lee entera la tabla %s (≈%.0f filas): un índice sobre las columnas del filtro la aligeraría", name, rows))
				}
			}
			for k, sub := range x {
				if k == "table" || k == "cost_info" {
					continue
				}
				switch sub.(type) {
				case map[string]any, []any:
					walk(sub, depth)
				}
			}
		case []any:
			for _, e := range x {
				walk(e, depth+1)
			}
		}
	}
	if ci, ok := qb["cost_info"].(map[string]any); ok {
		total = jnum(ci["query_cost"])
	}
	walk(qb, 0)
	if len(p.Lines) == 0 {
		p.Lines = []string{"sin tablas que leer (p. ej. SELECT de constantes)"}
	}
	p.Summary = fmt.Sprintf("Coste estimado %.2f · %s (estimación del optimizador, sin ejecutar)", total, weight(total))
	return p, nil
}

// SQLite: EXPLAIN QUERY PLAN → (id, parent, notused, detail) en árbol.
func litePlan(s *dbSess, ctx interface {
	Deadline() (time.Time, bool)
	Done() <-chan struct{}
	Err() error
	Value(any) any
}, stmt string) (dbPlan, error) {
	rows, err := s.conn.QueryContext(ctx, "EXPLAIN QUERY PLAN "+stmt)
	if err != nil {
		return dbPlan{}, err
	}
	defer rows.Close()
	depth := map[int]int{0: -1}
	var p dbPlan
	full := 0
	for rows.Next() {
		var id, parent, unused int
		var detail string
		if err := rows.Scan(&id, &parent, &unused, &detail); err != nil {
			return dbPlan{}, err
		}
		d := depth[parent] + 1
		depth[id] = d
		p.Lines = append(p.Lines, strings.Repeat("   ", d)+detail)
		if strings.HasPrefix(detail, "SCAN ") && !strings.Contains(detail, "INDEX") {
			full++
			p.Hints = append(p.Hints, "«"+detail+"» lee la tabla entera: con un índice sobre el filtro sería más ligera")
		}
	}
	if err := rows.Err(); err != nil {
		return dbPlan{}, err
	}
	w := "ligera (usa índices)"
	if full > 0 {
		w = fmt.Sprintf("%d lectura(s) completa(s) de tabla", full)
	}
	p.Summary = "Plan de SQLite (no da coste numérico): " + w
	return p, nil
}
