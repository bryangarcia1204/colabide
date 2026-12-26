package main

import (
	"net"
	"os"
	"strconv"
	"strings"
	"testing"
	"time"

	"go.mongodb.org/mongo-driver/v2/bson"
)

// Pruebas puras de MongoDB: se ejecutan siempre (no hace falta servidor).

func TestMongoJSONDelShell(t *testing.T) {
	src := `{nombre: 'Ana', "ciudad": "O'Grove", edad: {$gt: 30, $lte: 65.5}, _id: ObjectId("507f1f77bcf86cd799439011"),
		alta: ISODate("2024-01-02"), hora: new Date("2024-01-02T10:30:00+02:00"), n: NumberLong(5), i: NumberInt("7"),
		re: /an+a,b/i, l: [1, 2,], hex: 0x1F, neg: -3, // comentario
		/* otro */ nada: null, sí: true,}`
	v, err := mongoValue(src)
	if err != nil {
		t.Fatal(err)
	}
	d := v.Document()
	look := func(k ...string) bson.RawValue {
		t.Helper()
		x, err := d.LookupErr(k...)
		if err != nil {
			t.Fatalf("%v: %v", k, err)
		}
		return x
	}
	if look("nombre").StringValue() != "Ana" || look("ciudad").StringValue() != "O'Grove" {
		t.Error("textos")
	}
	if look("edad", "$gt").Int32() != 30 || look("edad", "$lte").Double() != 65.5 {
		t.Error("números anidados")
	}
	if look("_id").ObjectID().Hex() != "507f1f77bcf86cd799439011" {
		t.Error("ObjectId")
	}
	if look("alta").DateTime() != time.Date(2024, 1, 2, 0, 0, 0, 0, time.UTC).UnixMilli() {
		t.Errorf("ISODate sin hora = medianoche UTC: %v", look("alta").Time())
	}
	if look("hora").DateTime() != time.Date(2024, 1, 2, 8, 30, 0, 0, time.UTC).UnixMilli() {
		t.Errorf("new Date con zona: %v", look("hora").Time())
	}
	if look("n").Type != bson.TypeInt64 || look("n").Int64() != 5 || look("i").Type != bson.TypeInt32 {
		t.Error("NumberLong/NumberInt")
	}
	if p, o := look("re").Regex(); p != "an+a,b" || o != "i" {
		t.Errorf("regex: %q %q", p, o)
	}
	if vals, _ := look("l").Array().Values(); len(vals) != 2 {
		t.Error("coma final en la lista")
	}
	if look("hex").Int32() != 31 || look("neg").Int32() != -3 {
		t.Error("hex / negativo")
	}
	if look("nada").Type != bson.TypeNull || !look("sí").Boolean() {
		t.Error("null / clave con tilde")
	}
	// El orden de las claves se respeta (importa en sort y en los comandos).
	els, _ := d.Elements()
	if els[0].Key() != "nombre" || els[1].Key() != "ciudad" {
		t.Error("orden de claves")
	}
	for _, mal := range []string{`{a: b}`, `{a: ObjectId("xyz")}`, `{a: 'sin cerrar}`, `{a: ISODate("ayer")}`, `{a: Foo(1)}`, `{a: 1`} {
		if _, err := mongoValue(mal); err == nil {
			t.Errorf("debería fallar: %s", mal)
		}
	}
	if d, err := mongoDoc(""); err != nil || !mgEmptyDoc(d) {
		t.Error("filtro vacío = {}")
	}
	if _, err := mongoDoc("[1]"); err == nil {
		t.Error("una lista no es un documento")
	}
}

func TestMongoOrdenes(t *testing.T) {
	op, err := parseMongo(`db.clientes.find({ciudad: "Madrid"}, {nombre: 1}).sort({alta: -1}).skip(10).limit(-5);`)
	if err != nil {
		t.Fatal(err)
	}
	if op.Coll != "clientes" || op.Method != "find" || op.Proj == nil || op.Sort == nil || op.Skip != 10 || op.Limit != 5 || !op.HasLimit {
		t.Fatalf("find: %+v", op)
	}
	for stmt, want := range map[string][2]string{
		`db.sistema.usuarios.find()`:                                              {"sistema.usuarios", "find"},
		`db.getCollection("con espacio").findOne({})`:                             {"con espacio", "findOne"},
		`db["a-b"].countDocuments({a: /x,y)/})`:                                   {"a-b", "countDocuments"},
		`db.c.aggregate([{$match: {a: 1}}, {$group: {_id: "$b", n: {$sum: 1}}}])`: {"c", "aggregate"},
		`db.c.updateMany({a: 1}, {$set: {b: 2}}, {upsert: true})`:                 {"c", "updateMany"},
		`db.runCommand({ping: 1})`:                                                {"", "runCommand"},
	} {
		op, err := parseMongo(stmt)
		if err != nil {
			t.Errorf("%s: %v", stmt, err)
			continue
		}
		if op.Coll != want[0] || op.Method != want[1] {
			t.Errorf("%s: %q.%q", stmt, op.Coll, op.Method)
		}
	}
	if op, _ := parseMongo(`{"ping": 1}`); op == nil || op.Kind != "command" || op.cmdName() != "ping" {
		t.Error("comando JSON")
	}
	if op, _ := parseMongo("db.adminCommand({listDatabases: 1})"); op == nil || !op.Admin || op.Kind != "command" {
		t.Error("adminCommand")
	}
	if op, _ := parseMongo("show dbs"); op == nil || op.Kind != "show" || op.Word != "dbs" {
		t.Error("show dbs")
	}
	if op, _ := parseMongo("use banco"); op == nil || op.Kind != "use" || op.Word != "banco" {
		t.Error("use")
	}
	if op, _ := parseMongo("db.c.find({}).explain()"); op == nil || !op.Explain {
		t.Error("explain encadenado")
	}
	for stmt, frag := range map[string]string{
		"db.c.fnd({})":               "find",
		"db.c.count().limit(1)":      "sólo valen",
		"db.c.find() basura":         "sobra",
		"db.c.find({a: 1}":           "falta cerrar",
		"SELECT * FROM t":            "no entiendo",
		"db.c.find().pretty().foo()": "no lo sé aplicar",
		"db.c.find({}, 3)":           "proyección",
		"{}":                         "vacío",
	} {
		if _, err := parseMongo(stmt); err == nil || !strings.Contains(err.Error(), frag) {
			t.Errorf("%s: %v (quería «%s»)", stmt, err, frag)
		}
	}
}

func TestMongoConfirmaYSoloLectura(t *testing.T) {
	for stmt, want := range map[string]string{
		`db.c.find({a: 1})`:                           "",
		`db.c.countDocuments({})`:                     "",
		`db.c.aggregate([{$match: {}}])`:              "",
		`{"ping": 1}`:                                 "",
		`db.c.insertOne({a: 1})`:                      "inserta 1",
		`db.c.insertMany([{a: 1}, {a: 2}])`:           "inserta 2",
		`db.c.updateMany({a: 1}, {$set: {b: 2}})`:     "modifica",
		`db.c.updateMany({}, {$set: {b: 2}})`:         "TODOS",
		`db.c.deleteMany({})`:                         "TODOS",
		`db.c.deleteOne({_id: 1})`:                    "borra un",
		`db.c.drop()`:                                 "entera",
		`db.c.aggregate([{$match: {}}, {$out: "x"}])`: "$out",
		`{dropDatabase: 1}`:                           "base de datos entera",
		`{createUser: "x", pwd: "y", roles: []}`:      "createUser",
		`db.c.deleteMany({}).explain()`:               "",
	} {
		got := dbDanger("mongo", stmt)
		if (want == "") != (got == "") || !strings.Contains(got, want) {
			t.Errorf("%s: %q (quería %q)", stmt, got, want)
		}
	}
	for stmt, bloquea := range map[string]bool{
		`db.c.find()`: false, `{"ping": 1}`: false, `{serverStatus: 1}`: false, `db.c.insertOne({a: 1})`: true,
		`{createUser: "x", pwd: "y", roles: []}`: true, `db.c.deleteMany({}).explain()`: false, `use otra`: false,
	} {
		if (mongoROBlock(stmt) != "") != bloquea {
			t.Errorf("sólo lectura %s: %q", stmt, mongoROBlock(stmt))
		}
	}
}

func TestMongoURIContrasena(t *testing.T) {
	for _, c := range []struct{ uri, clean, user, pw, db string }{
		{"mongodb://ana:se%40creta@h1:27017,h2:27018/banco?authSource=admin", "mongodb://ana@h1:27017,h2:27018/banco?authSource=admin", "ana", "se@creta", "banco"},
		{"mongodb+srv://u:clave9@cluster0.ejemplo.net/?retryWrites=true", "mongodb+srv://u@cluster0.ejemplo.net/?retryWrites=true", "u", "clave9", ""},
		{"mongodb://u:a@b@servidor/db", "mongodb://u@servidor/db", "u", "a@b", "db"},
		{"mongodb://servidor:27017", "mongodb://servidor:27017", "", "", ""},
		{"mongodb://solo@servidor/x", "mongodb://solo@servidor/x", "solo", "", "x"},
	} {
		clean, user, pw, db, err := mongoURISplit(c.uri)
		if err != nil || clean != c.clean || user != c.user || pw != c.pw || db != c.db {
			t.Errorf("%s → %q %q %q %q %v", c.uri, clean, user, pw, db, err)
		}
		if c.pw != "" && strings.Contains(clean, c.pw) {
			t.Errorf("la contraseña sigue en la URI: %s", clean)
		}
	}
	for _, mal := range []string{"postgres://x", "mongodb://", "mongodb://u:p@/db"} {
		if _, _, _, _, err := mongoURISplit(mal); err == nil {
			t.Errorf("debería fallar: %s", mal)
		}
	}
	if e := mongoScrub(errDB("fallo con clave s3cr3t en medio"), "s3cr3t"); strings.Contains(e.Error(), "s3cr3t") {
		t.Error("mongoScrub")
	}
}

type errDB string

func (e errDB) Error() string { return string(e) }

func TestMongoTablaDeDocumentos(t *testing.T) {
	oid := bson.NewObjectID()
	d1, _ := bson.Marshal(bson.D{{Key: "nombre", Value: "Ana"}, {Key: "_id", Value: oid}, {Key: "dir", Value: bson.D{{Key: "calle", Value: "Mayor"}, {Key: "n", Value: 3}}},
		{Key: "tags", Value: bson.A{"a", "b"}}, {Key: "largo", Value: bson.D{{Key: "t", Value: strings.Repeat("x", 300)}}}})
	alta := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	d2, _ := bson.Marshal(bson.D{{Key: "_id", Value: 2}, {Key: "edad", Value: int64(30)}, {Key: "nulo", Value: nil}, {Key: "alta", Value: bson.NewDateTimeFromTime(alta)}})
	r := mongoTable([]bson.Raw{d1, d2})
	want := []string{"_id", "nombre", "dir", "tags", "largo", "edad", "nulo", "alta"}
	if strings.Join(r.Columns, ",") != strings.Join(want, ",") {
		t.Fatalf("columnas: %v", r.Columns)
	}
	row := r.Rows[0]
	if row[0] != oid.Hex() || row[1] != "Ana" || row[2] != `{"calle":"Mayor","n":3}` || row[3] != `["a","b"]` || row[5] != nil {
		t.Errorf("fila 1: %#v", row)
	}
	if s := row[4].(string); !strings.HasSuffix(s, "…") || len([]rune(s)) != mongoCellMax+1 {
		t.Errorf("lo anidado largo se resume: %d", len([]rune(s)))
	}
	row = r.Rows[1]
	if row[0] != "2" || row[1] != nil || row[5] != "30" || row[6] != nil || row[7] != "2026-03-04T05:06:07.000Z" {
		t.Errorf("fila 2: %#v", row)
	}
	if len(r.Docs) != 2 || !strings.Contains(r.Docs[0], `"calle": "Mayor"`) || !strings.Contains(r.Docs[0], strings.Repeat("x", 300)) {
		t.Errorf("el documento entero va a la vista JSON: %s", r.Docs[0])
	}
	if e := mongoTable(nil); len(e.Columns) != 0 || len(e.Rows) != 0 || !e.HasRows {
		t.Error("sin documentos")
	}
}

func TestMongoPlan(t *testing.T) {
	ixscan := map[string]any{
		"queryPlanner": map[string]any{
			"namespace": "banco.clientes",
			"winningPlan": map[string]any{"stage": "FETCH", "filter": map[string]any{"ciudad": map[string]any{"$eq": "Madrid"}},
				"inputStage": map[string]any{"stage": "IXSCAN", "indexName": "edad_1", "keyPattern": map[string]any{"edad": 1}, "direction": "forward"}},
			"rejectedPlans": []any{map[string]any{"stage": "COLLSCAN"}},
		},
	}
	p, err := mongoPlan(ixscan)
	if err != nil {
		t.Fatal(err)
	}
	if len(p.Lines) != 2 || !strings.Contains(p.Lines[1], "IXSCAN con índice edad_1") || !strings.Contains(p.Lines[0], "filtro") || len(p.Hints) != 0 {
		t.Errorf("IXSCAN: %+v", p)
	}
	if !strings.Contains(p.Summary, "FETCH") || !strings.Contains(p.Summary, "1 plan(es) descartado") || !strings.Contains(p.Summary, "sin ejecutar") {
		t.Errorf("resumen: %s", p.Summary)
	}
	// aggregate (el plan va dentro de stages[0].$cursor) y motor SBE (queryPlan)
	agg := map[string]any{"stages": []any{
		map[string]any{"$cursor": map[string]any{"queryPlanner": map[string]any{"winningPlan": map[string]any{"queryPlan": map[string]any{"stage": "COLLSCAN"}}}}},
		map[string]any{"$group": map[string]any{}},
	}}
	p, err = mongoPlan(agg)
	if err != nil || p.Lines[0] != "COLLSCAN" || len(p.Hints) != 1 || !strings.Contains(p.Lines[len(p.Lines)-1], "$group") {
		t.Errorf("aggregate: %+v %v", p, err)
	}
	if _, err := mongoPlan(map[string]any{"ok": 1}); err == nil {
		t.Error("sin plan")
	}
	// El comando explain no ejecuta nada (queryPlanner) y respeta deleteOne/deleteMany.
	op, _ := parseMongo("db.c.deleteMany({a: 1})")
	cmd, err := mongoExplainCmd(op)
	if err != nil || cmd[1].Value != "queryPlanner" {
		t.Fatalf("explain: %v %v", cmd, err)
	}
	b, _ := bson.MarshalExtJSON(cmd, false, false)
	if !strings.Contains(string(b), `"limit":0`) || !strings.Contains(string(b), `"delete":"c"`) {
		t.Errorf("explain delete: %s", b)
	}
	op, _ = parseMongo("db.c.insertOne({a: 1})")
	if _, err := mongoExplainCmd(op); err == nil {
		t.Error("insertOne no tiene plan")
	}
}

func TestMongoOrdenDeBases(t *testing.T) {
	got := mongoDBOrder([]string{"local", "zeta", "admin", "banco", "alfa"}, "banco")
	if strings.Join(got, ",") != "banco,alfa,zeta,admin,local" {
		t.Errorf("%v", got)
	}
	if got := mongoDBOrder(nil, "test"); len(got) != 1 || got[0] != "test" {
		t.Errorf("sin permiso de listDatabases: %v", got)
	}
}

// Contra un servidor real: contenedor colabide-prueba-mongo y COLABIDE_DB_MONGO="host:puerto:usuario:clave".
// Sin la variable, o si no responde, se salta.
func TestMongoServidor(t *testing.T) {
	v := os.Getenv("COLABIDE_DB_MONGO")
	if v == "" {
		t.Skip("sin COLABIDE_DB_MONGO (contenedor colabide-prueba-mongo)")
	}
	p := strings.SplitN(v, ":", 4)
	for len(p) < 4 {
		p = append(p, "")
	}
	if c, err := net.DialTimeout("tcp", net.JoinHostPort(p[0], p[1]), time.Second); err != nil {
		t.Skipf("colabide-prueba-mongo no responde en %s:%s", p[0], p[1])
	} else {
		c.Close()
	}
	port, _ := strconv.Atoi(p[1])
	sid, err := dbOpen(dbOpenParams{Kind: "mongo", Host: p[0], Port: port, User: p[2], Password: p[3], AuthDB: "admin", Database: "colabide_prueba"})
	if err != nil {
		t.Fatal(err)
	}
	defer dbClose(sid)
	q := func(s string, confirm bool) *dbResult {
		t.Helper()
		r, err := dbQuery(dbQueryParams{SID: sid, SQL: s, Confirm: confirm})
		if err != nil {
			t.Fatal(err)
		}
		return r
	}
	ok := func(s string) *dbResult {
		t.Helper()
		r := q(s, true)
		if r.Error != "" {
			t.Fatalf("%s: %s", s, r.Error)
		}
		return r
	}
	q("db.zt_clientes.drop()", true)
	if r := q(`db.zt_clientes.insertOne({nombre: "Ana"})`, false); r.Confirm == "" {
		t.Fatal("insertOne no pidió confirmación")
	}
	if r := ok("db.zt_clientes.countDocuments({})"); r.Text != "0" {
		t.Fatalf("se insertó sin confirmar: %s", r.Text)
	}
	ok(`db.zt_clientes.insertMany([{_id: 1, nombre: "Ana", ciudad: "Madrid", alta: ISODate("2026-01-02"), dir: {calle: "Mayor"}},
		{_id: 2, nombre: "Luis", edad: NumberLong(41)}, {_id: 3, nombre: "Eva", ciudad: "Sevilla"}])`)
	ok(`db.zt_clientes.createIndex({ciudad: 1}, {name: "ciudad_1"})`)
	r := ok(`db.zt_clientes.find({ciudad: {$exists: true}}).sort({nombre: 1})`)
	if len(r.Rows) != 2 || r.Columns[0] != "_id" || r.Rows[0][1] != "Ana" || len(r.Docs) != 2 {
		t.Fatalf("find: %+v", r)
	}
	if r := ok(`db.zt_clientes.findOne({_id: 99})`); r.Text != mongoNoDocument {
		t.Errorf("findOne vacío: %+v", r)
	}
	if r := ok(`db.zt_clientes.aggregate([{$group: {_id: null, n: {$sum: 1}}}])`); len(r.Rows) != 1 || r.Rows[0][1] != "3" {
		t.Errorf("aggregate: %+v", r)
	}
	if r := ok(`db.zt_clientes.updateOne({_id: 2}, {$set: {ciudad: "Bilbao"}})`); r.Affected != 1 {
		t.Errorf("updateOne: %+v", r)
	}
	if r := ok(`{"ping": 1}`); !strings.Contains(r.Text, `"ok"`) {
		t.Errorf("ping: %s", r.Text)
	}
	// Árbol
	sc, err := dbSchema(sid)
	if err != nil {
		t.Fatal(err)
	}
	dbs := sc.(map[string]any)["dbs"].([]mongoDBInfo)
	if dbs[0].Name != "colabide_prueba" {
		t.Fatalf("la base actual primero: %+v", dbs)
	}
	var cl *mongoCollInfo
	for i := range dbs[0].Collections {
		if dbs[0].Collections[i].Name == "zt_clientes" {
			cl = &dbs[0].Collections[i]
		}
	}
	if cl == nil || cl.Count != 3 || len(cl.Indexes) != 2 {
		t.Fatalf("colección en el árbol: %+v", cl)
	}
	// Datos: página con filtro y orden
	rr, _ := dbRows(dbRowsParams{SID: sid, Schema: "colabide_prueba", Table: "zt_clientes", Where: `{nombre: {$ne: "Eva"}}`, Order: "nombre", Desc: true, Limit: 1})
	if rr.Error != "" || len(rr.Rows) != 1 || !rr.Truncated || rr.Rows[0][1] != "Luis" {
		t.Fatalf("rows: %+v", rr)
	}
	// Explain sin ejecutar: usa el índice
	ex, _ := dbExplain(dbExplainParams{SID: sid, SQL: `db.zt_clientes.find({ciudad: "Madrid"})`})
	if ex.Error != "" || !strings.Contains(ex.Summary, "sin ejecutar") || !strings.Contains(strings.Join(func() []string {
		var l []string
		for _, r := range ex.Rows {
			l = append(l, r[0].(string))
		}
		return l
	}(), "\n"), "ciudad_1") {
		t.Errorf("explain: %+v", ex)
	}
	ex, _ = dbExplain(dbExplainParams{SID: sid, SQL: "db.zt_clientes.deleteMany({})"})
	if r := ok("db.zt_clientes.countDocuments({})"); ex.Error != "" || r.Text != "3" {
		t.Errorf("explain de deleteMany borró algo: %+v %s", ex, r.Text)
	}
	// Sólo lectura
	ro, err := dbOpen(dbOpenParams{Kind: "mongo", Host: p[0], Port: port, User: p[2], Password: p[3], AuthDB: "admin", Database: "colabide_prueba", ReadOnly: true})
	if err != nil {
		t.Fatal(err)
	}
	if r, _ := dbQuery(dbQueryParams{SID: ro, SQL: `db.zt_clientes.insertOne({a: 1})`, Confirm: true}); r.Error == "" {
		t.Error("sólo lectura dejó insertar")
	}
	if r, _ := dbQuery(dbQueryParams{SID: ro, SQL: `db.zt_clientes.find()`}); r.Error != "" || len(r.Rows) != 3 {
		t.Errorf("sólo lectura no deja leer: %+v", r)
	}
	if _, err := dbEdit(dbEditParams{SID: ro, Table: "zt_clientes"}); err == nil {
		t.Error("dbEdit en Mongo")
	}
	dbClose(ro)
	if r := q("db.zt_clientes.deleteMany({})", false); !strings.Contains(r.Confirm, "TODOS") {
		t.Errorf("deleteMany({}) sin aviso: %+v", r)
	}
	ok("db.zt_clientes.drop()")
	// Una contraseña mala no se cuela en el error.
	if _, err := dbOpen(dbOpenParams{Kind: "mongo", Host: p[0], Port: port, User: p[2], Password: "clave-mala-zt", AuthDB: "admin"}); err == nil || strings.Contains(err.Error(), "clave-mala-zt") {
		t.Errorf("contraseña mala: %v", err)
	}
}
