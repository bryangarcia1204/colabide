package main

// MongoDB en el gestor de bases de datos (al nivel de PostgreSQL, MySQL, SQLite y Redis).
//
// Conexión por servidor/puerto/usuario/base de autenticación o con una URI mongodb:// o
// mongodb+srv:// completa (la contraseña nunca va dentro de la URI guardada: la UI la saca
// antes de guardar y aquí se vuelve a separar por si acaso). Tiempos de conexión y de elección
// de servidor cortos (5 s) para que una base caída no congele nada.
//
// La consola entiende órdenes sencillas al estilo del shell de Mongo:
//
//	db.coleccion.find({filtro}, {proyección}).sort({…}).skip(n).limit(n)
//	findOne, countDocuments, estimatedDocumentCount, distinct, aggregate([…]),
//	insertOne/insertMany, updateOne/updateMany, replaceOne, deleteOne/deleteMany,
//	getIndexes, createIndex, dropIndex, drop, db.runCommand({…}), db.adminCommand({…}),
//	un comando JSON suelto ({"ping": 1}), show dbs, show collections y use <base>.
//
// Los filtros admiten el JSON relajado del shell (claves sin comillas, comillas simples,
// ObjectId("…"), ISODate("…"), NumberLong(…), /regex/i…), que se pasa a JSON extendido y se
// lee con bson.UnmarshalExtJSON. Lo que escribe pide confirmación (como lo peligroso en SQL) y
// en sólo lectura se rechaza.

import (
	"context"
	"crypto/tls"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/url"
	"slices"
	"sort"
	"strconv"
	"strings"
	"time"
	"unicode"
	"unicode/utf8"

	"go.mongodb.org/mongo-driver/v2/bson"
	"go.mongodb.org/mongo-driver/v2/mongo"
	"go.mongodb.org/mongo-driver/v2/mongo/options"
)

const (
	mongoTimeout    = 5 * time.Second // conexión y elección de servidor
	mongoTreeMax    = 3000            // colecciones en el árbol (como TREE_MAX en la UI)
	mongoDetailMax  = 300             // a cuántas se les piden recuento estimado e índices
	mongoCellMax    = 120             // resumen de un valor anidado en la tabla
	mongoDocMax     = 100000          // JSON de un documento en la vista JSON
	mongoDefaultDB  = "test"          // como el shell de Mongo
	mongoNoDocument = "null (ningún documento)"
)

// mongoSess: lo propio de una sesión MongoDB (cuelga de dbSess.mg).
type mongoSess struct {
	cli *mongo.Client
	db  string // base actual: la de la conexión; «use otra» la cambia
}

var mongoEmpty, _ = bson.Marshal(bson.D{})

// ---------------------------------------------------------------- conexión

// mongoURISplit separa la contraseña de una URI mongodb:// o mongodb+srv://.
// Devuelve la URI sin contraseña, el usuario y la contraseña (ya sin escapar) y la base de la ruta.
func mongoURISplit(uri string) (clean, user, pw, db string, err error) {
	uri = strings.TrimSpace(uri)
	var scheme string
	switch {
	case strings.HasPrefix(uri, "mongodb://"):
		scheme = "mongodb://"
	case strings.HasPrefix(uri, "mongodb+srv://"):
		scheme = "mongodb+srv://"
	default:
		return "", "", "", "", errors.New("la URI tiene que empezar por mongodb:// o mongodb+srv://")
	}
	rest := uri[len(scheme):]
	// El usuario va hasta la última @ antes de las opciones (?…); la autoridad acaba en el
	// primer / o ? que venga detrás.
	limit := len(rest)
	if q := strings.IndexByte(rest, '?'); q >= 0 {
		limit = q
	}
	at := strings.LastIndex(rest[:limit], "@")
	end := len(rest)
	if i := strings.IndexAny(rest[max(at, 0):], "/?"); i >= 0 {
		end = max(at, 0) + i
	}
	auth, tail := rest[:end], rest[end:]
	hosts := auth
	if at >= 0 {
		info := auth[:at]
		hosts = auth[at+1:]
		u, p, hasPw := strings.Cut(info, ":")
		if user, err = url.PathUnescape(u); err != nil {
			user = u
		}
		if hasPw {
			if pw, err = url.PathUnescape(p); err != nil {
				pw = p
			}
		}
		err = nil
		if hosts != "" && u != "" {
			hosts = u + "@" + hosts
		}
	}
	if hosts == "" {
		return "", "", "", "", errors.New("a la URI le falta el servidor")
	}
	if strings.HasPrefix(tail, "/") {
		p := tail[1:]
		if i := strings.IndexByte(p, '?'); i >= 0 {
			p = p[:i]
		}
		if d, e := url.PathUnescape(p); e == nil {
			db = d
		} else {
			db = p
		}
	}
	return scheme + hosts + tail, user, pw, db, nil
}

// mongoScrub quita la contraseña de un texto de error, por si el driver la repitiera.
func mongoScrub(err error, pw string) error {
	if err == nil || pw == "" {
		return err
	}
	m := err.Error()
	esc := url.QueryEscape(pw)
	if !strings.Contains(m, pw) && !strings.Contains(m, esc) {
		return err
	}
	return errors.New(strings.ReplaceAll(strings.ReplaceAll(m, pw, "***"), esc, "***"))
}

func mongoOpen(ctx context.Context, s *dbSess, p dbOpenParams) error {
	o := options.Client().SetAppName("ColabIDE").SetConnectTimeout(mongoTimeout).SetServerSelectionTimeout(mongoTimeout).SetMaxPoolSize(4)
	pw := p.Password
	db := strings.TrimSpace(p.Database)
	if uri := strings.TrimSpace(p.URI); uri != "" {
		clean, user, upw, udb, err := mongoURISplit(uri)
		if err != nil {
			return err
		}
		if pw == "" {
			pw = upw
		}
		if db == "" {
			db = udb
		}
		o.ApplyURI(clean)
		if user == "" {
			user = p.User
		}
		if user != "" {
			cred := options.Credential{}
			if o.Auth != nil {
				cred = *o.Auth
			}
			cred.Username = user
			if pw != "" {
				cred.Password, cred.PasswordSet = pw, true
			}
			if a := strings.TrimSpace(p.AuthDB); a != "" {
				cred.AuthSource = a
			}
			o.SetAuth(cred)
		}
	} else {
		if p.Port == 0 {
			p.Port = 27017
		}
		o.SetHosts([]string{net.JoinHostPort(p.Host, strconv.Itoa(p.Port))})
		// Un solo servidor: directo (si es de un replica set con nombres internos, no los busca).
		o.SetDirect(true)
		if p.User != "" {
			o.SetAuth(options.Credential{Username: p.User, Password: pw, PasswordSet: pw != "", AuthSource: firstNon(strings.TrimSpace(p.AuthDB), db, "admin")})
		}
	}
	if p.SSL == "require" {
		o.SetTLSConfig(&tls.Config{MinVersion: tls.VersionTLS12})
	}
	cli, err := mongo.Connect(o)
	if err != nil {
		return mongoScrub(err, pw)
	}
	pctx, cancel := context.WithTimeout(ctx, 2*mongoTimeout)
	defer cancel()
	if err := cli.Ping(pctx, nil); err != nil {
		dctx, dc := context.WithTimeout(context.Background(), 2*time.Second)
		_ = cli.Disconnect(dctx)
		dc()
		return mongoScrub(mongoErr(err), pw)
	}
	s.mg = &mongoSess{cli: cli, db: firstNon(db, mongoDefaultDB)}
	return nil
}

func mongoClose(s *dbSess) {
	if s.mg == nil {
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	_ = s.mg.cli.Disconnect(ctx)
}

// mongoErr: errores del driver más legibles.
func mongoErr(err error) error {
	if err == nil {
		return nil
	}
	m := err.Error()
	switch {
	case errors.Is(err, context.Canceled):
		return errors.New("cancelado")
	case strings.Contains(m, "server selection"):
		if strings.Contains(m, "connection refused") {
			return errors.New("no hay nadie escuchando en ese puerto (¿está arrancado MongoDB?)")
		}
		return errors.New("no responde ningún servidor MongoDB en 5 s (revisa servidor, puerto, TLS o la URI)")
	case strings.Contains(m, "AuthenticationFailed") || strings.Contains(m, "auth error"):
		return errors.New("usuario o contraseña incorrectos (o la base de autenticación, normalmente «admin»)")
	}
	return dbErr(err)
}

// ---------------------------------------------------------------- JSON del shell → JSON extendido

func mgIdentStart(s string) bool {
	r, _ := utf8.DecodeRuneInString(s)
	return r == '_' || r == '$' || unicode.IsLetter(r)
}

func mgIdentPart(c byte) bool {
	return c == '_' || c == '$' || c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c >= '0' && c <= '9'
}

func mgClip(s string, n int) string {
	if utf8.RuneCountInString(s) <= n {
		return s
	}
	return string([]rune(s)[:n]) + "…"
}

func mgQuote(s string) string {
	b, _ := json.Marshal(s)
	return string(b)
}

func mgSpace(c byte) bool {
	return c == ' ' || c == '\t' || c == '\r' || c == '\n'
}

// mgValueStart: ¿en src[i] empieza un valor? (para distinguir /regex/ de otra cosa)
func mgValueStart(src string, i int) bool {
	j := i - 1
	for j >= 0 && mgSpace(src[j]) {
		j--
	}
	return j < 0 || strings.IndexByte(":,[(", src[j]) >= 0
}

// shellToJSON pasa el JSON relajado del shell de Mongo (claves sin comillas, comillas simples,
// comas finales, comentarios, ObjectId("…"), ISODate("…"), NumberLong(…), /regex/i…) a JSON
// extendido estricto, que luego lee bson.UnmarshalExtJSON.
func shellToJSON(src string) (string, error) {
	var b strings.Builder
	n := len(src)
	for i := 0; i < n; {
		c := src[i]
		switch {
		case mgSpace(c):
			b.WriteByte(c)
			i++
		case c == '/' && i+1 < n && src[i+1] == '/':
			for i < n && src[i] != '\n' {
				i++
			}
		case c == '/' && i+1 < n && src[i+1] == '*':
			j := strings.Index(src[i+2:], "*/")
			if j < 0 {
				return "", errors.New("falta cerrar un comentario /* … */")
			}
			i += j + 4
		case c == '"' || c == '\'' || c == '`':
			s, j, err := mgJSString(src, i)
			if err != nil {
				return "", err
			}
			b.WriteString(mgQuote(s))
			i = j
		case c == '/' && mgValueStart(src, i):
			pat, flags, j, err := mgJSRegex(src, i)
			if err != nil {
				return "", err
			}
			f := []byte(flags)
			slices.Sort(f)
			b.WriteString(`{"$regularExpression":{"pattern":` + mgQuote(pat) + `,"options":` + mgQuote(string(f)) + "}}")
			i = j
		case c == ',':
			// coma final antes de } o ]: fuera
			j := i + 1
			for j < n && mgSpace(src[j]) {
				j++
			}
			if j >= n || src[j] != '}' && src[j] != ']' {
				b.WriteByte(',')
			}
			i++
		case c == '-' || c == '+' || c == '.' || c >= '0' && c <= '9':
			j := i
			if src[j] == '-' || src[j] == '+' {
				j++
			}
			if j < n && mgIdentStart(src[j:]) { // -Infinity
				k := j
				for k < n && mgIdentPart(src[k]) {
					k++
				}
				if src[j:k] != "Infinity" {
					return "", fmt.Errorf("número no válido cerca de «%s»", mgClip(src[i:], 20))
				}
				sign := ""
				if c == '-' {
					sign = "-"
				}
				b.WriteString(`{"$numberDouble":"` + sign + `Infinity"}`)
				i = k
				continue
			}
			for j < n && (src[j] >= '0' && src[j] <= '9' || strings.IndexByte(".eExXabcdfABCDF_", src[j]) >= 0 ||
				(src[j] == '-' || src[j] == '+') && (src[j-1] == 'e' || src[j-1] == 'E')) {
				j++
			}
			num, err := mgJSNumber(src[i:j])
			if err != nil {
				return "", err
			}
			b.WriteString(num)
			i = j
		case mgIdentStart(src[i:]):
			j := i
			for j < n {
				r, sz := utf8.DecodeRuneInString(src[j:])
				if !(r == '_' || r == '$' || unicode.IsLetter(r) || unicode.IsDigit(r)) {
					break
				}
				j += sz
			}
			word := src[i:j]
			k := j
			for k < n && mgSpace(src[k]) {
				k++
			}
			if k < n && src[k] == ':' {
				b.WriteString(mgQuote(word)) // clave sin comillas
				i = j
				continue
			}
			i = j
			switch word {
			case "true", "false", "null":
				b.WriteString(word)
				continue
			case "undefined":
				b.WriteString("null")
				continue
			case "Infinity":
				b.WriteString(`{"$numberDouble":"Infinity"}`)
				continue
			case "NaN":
				b.WriteString(`{"$numberDouble":"NaN"}`)
				continue
			case "new":
				continue
			}
			if k < n && src[k] == '(' {
				end, err := mgJSClose(src, k)
				if err != nil {
					return "", err
				}
				out, err := mgJSCtor(word, src[k+1:end])
				if err != nil {
					return "", err
				}
				b.WriteString(out)
				i = end + 1
				continue
			}
			return "", fmt.Errorf("«%s» no es un valor: ¿le faltan las comillas?", word)
		default:
			b.WriteByte(c)
			i++
		}
	}
	return b.String(), nil
}

// mgJSString lee un texto entre comillas (simples, dobles o invertidas) con los escapes de JS.
func mgJSString(src string, i int) (string, int, error) {
	q := src[i]
	var b strings.Builder
	for j := i + 1; j < len(src); j++ {
		c := src[j]
		if c == q {
			return b.String(), j + 1, nil
		}
		if c != '\\' {
			b.WriteByte(c)
			continue
		}
		j++
		if j >= len(src) {
			break
		}
		switch e := src[j]; e {
		case 'n':
			b.WriteByte('\n')
		case 't':
			b.WriteByte('\t')
		case 'r':
			b.WriteByte('\r')
		case 'b':
			b.WriteByte('\b')
		case 'f':
			b.WriteByte('\f')
		case 'v':
			b.WriteByte('\v')
		case '0':
			b.WriteByte(0)
		case 'u', 'x':
			w := 4
			if e == 'x' {
				w = 2
			}
			if j+w < len(src) {
				if v, err := strconv.ParseUint(src[j+1:j+1+w], 16, 32); err == nil {
					b.WriteRune(rune(v))
					j += w
					continue
				}
			}
			b.WriteByte(e)
		case '\n':
			// continuación de línea
		default:
			b.WriteByte(e)
		}
	}
	return "", 0, errors.New("falta cerrar unas comillas")
}

// mgJSRegex lee /patrón/opciones.
func mgJSRegex(src string, i int) (pat, flags string, end int, err error) {
	inClass := false
	for j := i + 1; j < len(src); j++ {
		switch c := src[j]; {
		case c == '\\':
			j++
		case c == '[':
			inClass = true
		case c == ']':
			inClass = false
		case c == '\n':
			return "", "", 0, errors.New("falta cerrar la expresión regular /…/")
		case c == '/' && !inClass:
			k := j + 1
			for k < len(src) && src[k] >= 'a' && src[k] <= 'z' {
				k++
			}
			return src[i+1 : j], src[j+1 : k], k, nil
		}
	}
	return "", "", 0, errors.New("falta cerrar la expresión regular /…/")
}

// mgJSSkip: si en src[j] empieza un texto, un comentario o una /regex/, dónde acaba (j si no).
func mgJSSkip(src string, j int) (int, error) {
	c := src[j]
	switch {
	case c == '"' || c == '\'' || c == '`':
		_, k, err := mgJSString(src, j)
		return k, err
	case c == '/' && j+1 < len(src) && src[j+1] == '/':
		for j < len(src) && src[j] != '\n' {
			j++
		}
		return j, nil
	case c == '/' && j+1 < len(src) && src[j+1] == '*':
		k := strings.Index(src[j+2:], "*/")
		if k < 0 {
			return 0, errors.New("falta cerrar un comentario /* … */")
		}
		return j + k + 4, nil
	case c == '/' && mgValueStart(src, j):
		_, _, k, err := mgJSRegex(src, j)
		return k, err
	}
	return j, nil
}

// mgJSClose: posición del paréntesis/corchete/llave que cierra el abierto en src[i].
func mgJSClose(src string, i int) (int, error) {
	pairs := map[byte]byte{'(': ')', '[': ']', '{': '}'}
	var stack []byte
	for j := i; j < len(src); j++ {
		k, err := mgJSSkip(src, j)
		if err != nil {
			return 0, err
		}
		if k != j {
			j = k - 1
			continue
		}
		c := src[j]
		switch {
		case pairs[c] != 0:
			stack = append(stack, pairs[c])
		case c == ')' || c == ']' || c == '}':
			if len(stack) == 0 || stack[len(stack)-1] != c {
				return 0, fmt.Errorf("«%c» de más o mal emparejado", c)
			}
			stack = stack[:len(stack)-1]
			if len(stack) == 0 {
				return j, nil
			}
		}
	}
	return 0, fmt.Errorf("falta cerrar «%c»", src[i])
}

// mgJSSplit parte por las comas de primer nivel (argumentos de una llamada).
func mgJSSplit(src string) ([]string, error) {
	var out []string
	start := 0
	for j := 0; j < len(src); j++ {
		k, err := mgJSSkip(src, j)
		if err != nil {
			return nil, err
		}
		if k != j {
			j = k - 1
			continue
		}
		switch c := src[j]; c {
		case '(', '[', '{':
			k, err := mgJSClose(src, j)
			if err != nil {
				return nil, err
			}
			j = k
		case ',':
			out = append(out, strings.TrimSpace(src[start:j]))
			start = j + 1
		}
	}
	if t := strings.TrimSpace(src[start:]); t != "" {
		out = append(out, t)
	}
	return out, nil
}

func mgJSNumber(t string) (string, error) {
	t = strings.TrimPrefix(strings.ReplaceAll(t, "_", ""), "+")
	neg := strings.HasPrefix(t, "-")
	u := strings.TrimPrefix(t, "-")
	if strings.HasPrefix(u, "0x") || strings.HasPrefix(u, "0X") {
		v, err := strconv.ParseInt(u[2:], 16, 64)
		if err != nil {
			return "", fmt.Errorf("número no válido «%s»", t)
		}
		if neg {
			v = -v
		}
		return strconv.FormatInt(v, 10), nil
	}
	if strings.HasPrefix(u, ".") {
		u = "0" + u
	}
	if strings.HasSuffix(u, ".") {
		u += "0"
	}
	if _, err := strconv.ParseFloat(u, 64); err != nil || strings.ContainsAny(u, "xXabcdfABCDF") {
		return "", fmt.Errorf("número no válido «%s»", t)
	}
	if neg {
		return "-" + u, nil
	}
	return u, nil
}

// mongoParseDate: fechas como las entiende ISODate() (sin zona = UTC).
func mongoParseDate(s string) (time.Time, error) {
	s = strings.TrimSpace(s)
	for _, l := range []string{time.RFC3339Nano, "2006-01-02T15:04:05.999999999Z0700", "2006-01-02T15:04:05.999999999", "2006-01-02T15:04",
		"2006-01-02 15:04:05.999999999Z07:00", "2006-01-02 15:04:05.999999999", "2006-01-02 15:04", "2006-01-02"} {
		if t, err := time.Parse(l, s); err == nil {
			return t, nil
		}
	}
	return time.Time{}, fmt.Errorf("fecha no válida «%s» (usa 2026-01-31 o 2026-01-31T10:00:00Z)", s)
}

// mgJSCtor: ObjectId("…"), ISODate("…"), NumberLong(…)… como JSON extendido.
func mgJSCtor(name, inner string) (string, error) {
	parts, err := mgJSSplit(inner)
	if err != nil {
		return "", err
	}
	args := make([]any, 0, len(parts))
	for _, p := range parts {
		j, err := shellToJSON(p)
		if err != nil {
			return "", err
		}
		dec := json.NewDecoder(strings.NewReader(j))
		dec.UseNumber()
		var v any
		if err := dec.Decode(&v); err != nil {
			return "", fmt.Errorf("%s(…): argumento no válido", name)
		}
		args = append(args, v)
	}
	str := func(i int) (string, bool) {
		if i >= len(args) {
			return "", false
		}
		switch x := args[i].(type) {
		case string:
			return x, true
		case json.Number:
			return x.String(), true
		}
		return "", false
	}
	ext := func(k, v string) string { return "{" + mgQuote(k) + ":" + mgQuote(v) + "}" }
	switch name {
	case "ObjectId", "ObjectID":
		if len(args) == 0 {
			return ext("$oid", bson.NewObjectID().Hex()), nil
		}
		s, ok := str(0)
		if _, err := bson.ObjectIDFromHex(s); !ok || err != nil {
			return "", fmt.Errorf("ObjectId(\"%s\") no es válido: son 24 caracteres hexadecimales", s)
		}
		return ext("$oid", s), nil
	case "ISODate", "Date":
		t := time.Now()
		if len(args) > 0 {
			switch x := args[0].(type) {
			case json.Number:
				ms, err := x.Int64()
				if err != nil {
					return "", fmt.Errorf("%s(%s): milisegundos no válidos", name, x)
				}
				t = time.UnixMilli(ms)
			case string:
				if t, err = mongoParseDate(x); err != nil {
					return "", err
				}
			default:
				return "", fmt.Errorf("%s(…): pon la fecha entre comillas", name)
			}
		}
		return `{"$date":{"$numberLong":"` + strconv.FormatInt(t.UnixMilli(), 10) + `"}}`, nil
	case "NumberLong", "Long":
		s, ok := str(0)
		if _, err := strconv.ParseInt(s, 10, 64); !ok || err != nil {
			return "", fmt.Errorf("%s(%s) no es un entero", name, s)
		}
		return ext("$numberLong", s), nil
	case "NumberInt", "Int32":
		s, ok := str(0)
		if _, err := strconv.ParseInt(s, 10, 32); !ok || err != nil {
			return "", fmt.Errorf("%s(%s) no es un entero de 32 bits", name, s)
		}
		return ext("$numberInt", s), nil
	case "NumberDecimal", "Decimal128":
		s, ok := str(0)
		if !ok {
			return "", fmt.Errorf("%s(…): falta el número", name)
		}
		return ext("$numberDecimal", s), nil
	case "UUID":
		s, ok := str(0)
		if !ok {
			return "", errors.New("UUID(\"…\"): falta el texto")
		}
		return ext("$uuid", s), nil
	case "MinKey":
		return `{"$minKey":1}`, nil
	case "MaxKey":
		return `{"$maxKey":1}`, nil
	case "Timestamp":
		t, ok1 := str(0)
		in, ok2 := str(1)
		if !ok1 || !ok2 {
			return "", errors.New("Timestamp(segundos, incremento)")
		}
		return `{"$timestamp":{"t":` + t + `,"i":` + in + "}}", nil
	}
	return "", fmt.Errorf("no sé convertir %s(…): usa ObjectId, ISODate, NumberLong, NumberInt, NumberDecimal, UUID o Timestamp", name)
}

// mongoValue: un valor del shell como bson.RawValue (documento, lista, número…).
func mongoValue(js string) (bson.RawValue, error) {
	j, err := shellToJSON(js)
	if err != nil {
		return bson.RawValue{}, err
	}
	if strings.TrimSpace(j) == "" {
		return bson.RawValue{}, errors.New("falta un valor")
	}
	var r bson.Raw
	if err := bson.UnmarshalExtJSON([]byte(`{"v":`+j+"\n}"), false, &r); err != nil {
		return bson.RawValue{}, fmt.Errorf("JSON no válido: %v", err)
	}
	return r.LookupErr("v")
}

// mongoDoc: un documento del shell ("" = {}).
func mongoDoc(js string) (bson.Raw, error) {
	if strings.TrimSpace(js) == "" {
		return mongoEmpty, nil
	}
	v, err := mongoValue(js)
	if err != nil {
		return nil, err
	}
	d, ok := v.DocumentOK()
	if !ok {
		return nil, fmt.Errorf("se esperaba un documento {…} y llegó %s", v.Type)
	}
	return d, nil
}

// ---------------------------------------------------------------- órdenes del shell

type mongoOp struct {
	Kind     string // show | use | command | method
	Word     string // show: dbs | collections; use: base
	Coll     string
	Method   string
	Args     []bson.RawValue
	Sort     bson.Raw
	Proj     bson.Raw
	Limit    int64
	HasLimit bool
	Skip     int64
	Explain  bool
	Admin    bool // db.adminCommand
}

var mongoCollMethods = map[string]bool{
	"find": true, "findOne": true, "countDocuments": true, "count": true, "estimatedDocumentCount": true, "distinct": true, "aggregate": true,
	"insertOne": true, "insertMany": true, "updateOne": true, "updateMany": true, "replaceOne": true, "deleteOne": true, "deleteMany": true,
	"getIndexes": true, "createIndex": true, "dropIndex": true, "drop": true,
}

var mongoDBMethods = map[string]bool{"runCommand": true, "adminCommand": true, "getCollectionNames": true, "stats": true, "dropDatabase": true}

// Comandos que sólo leen (en minúsculas): en sólo lectura no se deja otro, y los demás piden confirmación.
var mongoReadCmds = map[string]bool{}

func init() {
	for _, c := range strings.Fields(`ping buildinfo serverstatus dbstats collstats datasize listcollections listdatabases listindexes count find
		distinct explain hello ismaster connectionstatus hostinfo getlog currentop top getparameter getcmdlineopts features
		replsetgetstatus replsetgetconfig usersinfo rolesinfo lockinfo whatsmyuri listcommands`) {
		mongoReadCmds[c] = true
	}
}

// parseMongo entiende una orden de la consola o de un script .mongodb.
func parseMongo(stmt string) (*mongoOp, error) {
	s := strings.TrimSpace(stmt)
	for strings.HasSuffix(s, ";") {
		s = strings.TrimSpace(strings.TrimSuffix(s, ";"))
	}
	low := strings.ToLower(s)
	f := strings.Fields(s)
	switch {
	case s == "":
		return nil, errors.New("orden vacía")
	case low == "show dbs" || low == "show databases":
		return &mongoOp{Kind: "show", Word: "dbs"}, nil
	case low == "show collections" || low == "show tables":
		return &mongoOp{Kind: "show", Word: "collections"}, nil
	case len(f) == 2 && strings.ToLower(f[0]) == "use":
		return &mongoOp{Kind: "use", Word: strings.Trim(f[1], "\"'`")}, nil
	case strings.HasPrefix(s, "{"):
		d, err := mongoDoc(s)
		if err != nil {
			return nil, err
		}
		if mgEmptyDoc(d) {
			return nil, errors.New("comando vacío: p. ej. {\"ping\": 1}")
		}
		return &mongoOp{Kind: "command", Args: []bson.RawValue{{Type: bson.TypeEmbeddedDocument, Value: d}}}, nil
	case !strings.HasPrefix(s, "db.") && !strings.HasPrefix(s, "db["):
		return nil, errors.New("no entiendo la orden: usa db.coleccion.find({…}), un comando JSON como {\"ping\": 1}, show dbs, show collections o use <base>")
	}
	op := &mongoOp{Kind: "method"}
	i := 2
	skipSp := func() {
		for i < len(s) && mgSpace(s[i]) {
			i++
		}
	}
	ident := func() string {
		j := i
		for i < len(s) && mgIdentPart(s[i]) {
			i++
		}
		return s[j:i]
	}
	readArgs := func() ([]bson.RawValue, error) {
		end, err := mgJSClose(s, i)
		if err != nil {
			return nil, err
		}
		parts, err := mgJSSplit(s[i+1 : end])
		if err != nil {
			return nil, err
		}
		i = end + 1
		var out []bson.RawValue
		for _, p := range parts {
			v, err := mongoValue(p)
			if err != nil {
				return nil, err
			}
			out = append(out, v)
		}
		return out, nil
	}
	if s[i] == '[' { // db["mi colección"].find()
		i++
		skipSp()
		if i >= len(s) || s[i] != '"' && s[i] != '\'' {
			return nil, errors.New("db[…]: el nombre de la colección va entre comillas")
		}
		name, j, err := mgJSString(s, i)
		if err != nil {
			return nil, err
		}
		i = j
		skipSp()
		if i >= len(s) || s[i] != ']' {
			return nil, errors.New("db[…]: falta el corchete de cierre")
		}
		i++
		skipSp()
		if i >= len(s) || s[i] != '.' {
			return nil, errors.New("falta el método: db[\"x\"].find()")
		}
		i++
		op.Coll = name
		op.Method = ident()
	} else {
		i = 3 // tras «db.»
		j := i
		for i < len(s) && (mgIdentPart(s[i]) || s[i] == '.' || s[i] == '-') {
			i++
		}
		path := strings.Split(s[j:i], ".")
		op.Method = path[len(path)-1]
		op.Coll = strings.Join(path[:len(path)-1], ".")
	}
	skipSp()
	if i >= len(s) || s[i] != '(' {
		if op.Coll == "" {
			return nil, fmt.Errorf("falta el método: db.%s.find()", op.Method)
		}
		return nil, fmt.Errorf("falta «(» tras %s", op.Method)
	}
	args, err := readArgs()
	if err != nil {
		return nil, err
	}
	if op.Coll == "" && op.Method == "getCollection" {
		if len(args) != 1 || args[0].Type != bson.TypeString {
			return nil, errors.New("getCollection(\"nombre\")")
		}
		op.Coll = args[0].StringValue()
		skipSp()
		if i >= len(s) || s[i] != '.' {
			return nil, errors.New("falta el método tras getCollection(…)")
		}
		i++
		op.Method = ident()
		skipSp()
		if i >= len(s) || s[i] != '(' {
			return nil, fmt.Errorf("falta «(» tras %s", op.Method)
		}
		if args, err = readArgs(); err != nil {
			return nil, err
		}
	}
	op.Args = args
	if op.Coll == "" {
		if !mongoDBMethods[op.Method] {
			return nil, fmt.Errorf("db.%s(…) no lo conozco: usa db.coleccion.método(…), db.runCommand({…}) o db.adminCommand({…})", op.Method)
		}
		if op.Method == "runCommand" || op.Method == "adminCommand" {
			if len(args) != 1 || args[0].Type != bson.TypeEmbeddedDocument {
				return nil, fmt.Errorf("db.%s({comando: 1})", op.Method)
			}
			op.Kind, op.Admin = "command", op.Method == "adminCommand"
		}
	} else if !mongoCollMethods[op.Method] {
		names := make([]string, 0, len(mongoCollMethods))
		for k := range mongoCollMethods {
			names = append(names, k)
		}
		sort.Strings(names)
		if p := mongoSimilar(op.Method, names); p != "" {
			return nil, fmt.Errorf("«%s» no es un método que conozca. ¿Quisiste decir %s?", op.Method, p)
		}
		return nil, fmt.Errorf("«%s» no es un método que conozca (%s)", op.Method, strings.Join(names, ", "))
	}
	// Encadenados: .sort({…}).skip(n).limit(n).projection({…}).explain()
	for {
		skipSp()
		if i >= len(s) {
			break
		}
		if s[i] != '.' {
			return nil, fmt.Errorf("sobra «%s» al final", mgClip(s[i:], 30))
		}
		i++
		m := ident()
		skipSp()
		if i >= len(s) || s[i] != '(' {
			return nil, fmt.Errorf("falta «(» tras %s", m)
		}
		a, err := readArgs()
		if err != nil {
			return nil, err
		}
		num := func() (int64, error) {
			if len(a) != 1 {
				return 0, fmt.Errorf(".%s(n): falta el número", m)
			}
			if v, ok := a[0].AsInt64OK(); ok {
				return v, nil
			}
			if f, ok := a[0].DoubleOK(); ok {
				return int64(f), nil
			}
			return 0, fmt.Errorf(".%s(n): «n» tiene que ser un número", m)
		}
		doc := func() (bson.Raw, error) {
			if len(a) != 1 || a[0].Type != bson.TypeEmbeddedDocument {
				return nil, fmt.Errorf(".%s({…}): falta el documento", m)
			}
			return a[0].Document(), nil
		}
		switch m {
		case "sort":
			if op.Sort, err = doc(); err != nil {
				return nil, err
			}
		case "projection", "project":
			if op.Proj, err = doc(); err != nil {
				return nil, err
			}
		case "limit":
			n, err := num()
			if err != nil {
				return nil, err
			}
			op.Limit, op.HasLimit = max(n, -n), true
		case "skip":
			if op.Skip, err = num(); err != nil {
				return nil, err
			}
			if op.Skip < 0 {
				return nil, errors.New(".skip(n): n no puede ser negativo")
			}
		case "explain":
			op.Explain = true
		case "pretty", "toArray", "itcount":
		default:
			return nil, fmt.Errorf(".%s(…) no lo sé aplicar: usa sort, skip, limit, projection o explain", m)
		}
	}
	if (op.Sort != nil || op.HasLimit || op.Skip > 0 || op.Proj != nil) && op.Method != "find" && op.Method != "findOne" {
		return nil, fmt.Errorf("sort/skip/limit/projection sólo valen tras find o findOne (no tras %s)", op.Method)
	}
	if (op.Method == "find" || op.Method == "findOne") && len(args) > 1 {
		if args[1].Type != bson.TypeEmbeddedDocument {
			return nil, errors.New("el segundo argumento de find es la proyección: {campo: 1}")
		}
		if op.Proj == nil {
			op.Proj = args[1].Document()
		}
	}
	return op, nil
}

// mongoSimilar: el nombre más parecido (para «¿quisiste decir…?»).
func mongoSimilar(w string, cands []string) string {
	best, bd := "", 3
	lw := strings.ToLower(w)
	for _, c := range cands {
		if d := mgLevenshtein(lw, strings.ToLower(c)); d < bd {
			best, bd = c, d
		}
	}
	return best
}

func mgLevenshtein(a, b string) int {
	ra, rb := []rune(a), []rune(b)
	prev := make([]int, len(rb)+1)
	for j := range prev {
		prev[j] = j
	}
	for i := 1; i <= len(ra); i++ {
		cur := make([]int, len(rb)+1)
		cur[0] = i
		for j := 1; j <= len(rb); j++ {
			cost := 1
			if ra[i-1] == rb[j-1] {
				cost = 0
			}
			cur[j] = min(prev[j]+1, cur[j-1]+1, prev[j-1]+cost)
		}
		prev = cur
	}
	return prev[len(rb)]
}

// doc: el argumento n como documento ({} si no está).
func (op *mongoOp) doc(n int) (bson.Raw, error) {
	if n >= len(op.Args) {
		return mongoEmpty, nil
	}
	d, ok := op.Args[n].DocumentOK()
	if !ok {
		return nil, fmt.Errorf("%s: el argumento %d tiene que ser un documento {…}", op.Method, n+1)
	}
	return d, nil
}

// cmdName: el nombre de un comando de base de datos (su primera clave).
func (op *mongoOp) cmdName() string {
	if op.Kind != "command" || len(op.Args) == 0 {
		return ""
	}
	els, err := op.Args[0].Document().Elements()
	if err != nil || len(els) == 0 {
		return ""
	}
	return els[0].Key()
}

func mgEmptyDoc(d bson.Raw) bool {
	return len(d) <= 5
}

// pipelineWrites: ¿el aggregate escribe ($out/$merge)?
func pipelineWrites(v bson.RawValue) bool {
	arr, ok := v.ArrayOK()
	if !ok {
		return false
	}
	vals, _ := arr.Values()
	for _, st := range vals {
		if d, ok := st.DocumentOK(); ok {
			if els, _ := d.Elements(); len(els) > 0 && (els[0].Key() == "$out" || els[0].Key() == "$merge") {
				return true
			}
		}
	}
	return false
}

// danger: por qué esta orden pide confirmación ("" si sólo lee). Todo lo que escribe la pide.
func (op *mongoOp) danger() string {
	switch op.Kind {
	case "show", "use":
		return ""
	case "command":
		name := op.cmdName()
		ln := strings.ToLower(name)
		switch {
		case mongoReadCmds[ln]:
			return ""
		case ln == "aggregate":
			if p, err := op.Args[0].Document().LookupErr("pipeline"); err == nil && !pipelineWrites(p) {
				return ""
			}
			return "el aggregate escribe en otra colección ($out/$merge)"
		case ln == "dropdatabase":
			return "borra la base de datos entera"
		case ln == "drop":
			return "borra una colección entera con sus índices"
		case ln == "shutdown":
			return "apaga el servidor MongoDB"
		}
		return fmt.Sprintf("el comando «%s» puede cambiar datos o la configuración del servidor", name)
	}
	if op.Explain {
		return "" // explain en modo queryPlanner no ejecuta nada
	}
	filterEmpty := func() bool {
		d, err := op.doc(0)
		return err == nil && mgEmptyDoc(d)
	}
	switch op.Method {
	case "insertOne":
		return "escribe en la base: inserta 1 documento en " + op.Coll
	case "insertMany":
		n := 0
		if len(op.Args) > 0 {
			if arr, ok := op.Args[0].ArrayOK(); ok {
				vals, _ := arr.Values()
				n = len(vals)
			}
		}
		return fmt.Sprintf("escribe en la base: inserta %d documento(s) en %s", n, op.Coll)
	case "updateOne", "replaceOne":
		return "modifica un documento de " + op.Coll
	case "updateMany":
		if filterEmpty() {
			return "updateMany con el filtro vacío cambia TODOS los documentos de " + op.Coll
		}
		return "modifica documentos de " + op.Coll
	case "deleteOne":
		return "borra un documento de " + op.Coll
	case "deleteMany":
		if filterEmpty() {
			return "deleteMany con el filtro vacío borra TODOS los documentos de " + op.Coll
		}
		return "borra documentos de " + op.Coll
	case "drop":
		return "borra la colección " + op.Coll + " entera con sus índices"
	case "dropDatabase":
		return "borra la base de datos entera"
	case "createIndex":
		return "crea un índice en " + op.Coll + " (con muchos documentos puede cargar el servidor)"
	case "dropIndex":
		return "borra un índice de " + op.Coll
	case "aggregate":
		if len(op.Args) > 0 && pipelineWrites(op.Args[0]) {
			return "el aggregate escribe en otra colección ($out/$merge)"
		}
	}
	return ""
}

// mongoDanger: para dbDanger (confirmación antes de ejecutar).
func mongoDanger(stmt string) string {
	op, err := parseMongo(stmt)
	if err != nil {
		return "" // el error se cuenta al ejecutar
	}
	return op.danger()
}

// mongoROBlock: en una conexión de sólo lectura, lo que no se deja ejecutar ("" si se puede).
func mongoROBlock(stmt string) string {
	op, err := parseMongo(stmt)
	if err != nil || op.Explain || op.danger() == "" {
		return ""
	}
	if op.Kind == "command" {
		return "conexión en sólo lectura: el comando «" + op.cmdName() + "» no está entre los de sólo lectura"
	}
	return "conexión en sólo lectura: " + op.Method + " escribe"
}

// ---------------------------------------------------------------- documentos → tabla

// mongoCell: un valor de primer nivel para la tabla (lo anidado, resumido como JSON corto).
func mongoCell(rv bson.RawValue) any {
	switch rv.Type {
	case bson.TypeNull, bson.TypeUndefined:
		return nil
	case bson.TypeString:
		return dbCell(rv.StringValue())
	case bson.TypeObjectID:
		return rv.ObjectID().Hex()
	case bson.TypeDateTime:
		return rv.Time().UTC().Format("2006-01-02T15:04:05.000Z")
	case bson.TypeInt32:
		return strconv.Itoa(int(rv.Int32()))
	case bson.TypeInt64:
		return strconv.FormatInt(rv.Int64(), 10)
	case bson.TypeDouble:
		return strconv.FormatFloat(rv.Double(), 'g', -1, 64)
	case bson.TypeBoolean:
		return strconv.FormatBool(rv.Boolean())
	case bson.TypeDecimal128:
		return rv.Decimal128().String()
	}
	return mongoShort(rv, mongoCellMax)
}

// mongoShort: el valor como JSON extendido relajado en una línea, recortado a n caracteres.
func mongoShort(rv bson.RawValue, n int) string {
	b, err := bson.MarshalExtJSON(bson.D{{Key: "v", Value: rv}}, false, false)
	if err != nil {
		return rv.String()
	}
	s := strings.TrimSpace(string(b))
	s = strings.TrimSuffix(strings.TrimPrefix(s, `{"v":`), "}")
	return mgClip(s, n)
}

// mongoPretty: el documento entero sangrado (para la vista JSON).
func mongoPretty(d bson.Raw) string {
	b, err := bson.MarshalExtJSONIndent(d, false, false, "", "  ")
	if err != nil {
		return mgQuote(d.String())
	}
	if len(b) > mongoDocMax {
		return mgQuote(fmt.Sprintf("(documento de %d KB: demasiado grande para la vista JSON)", len(b)/1024))
	}
	return string(b)
}

// mongoTable: columnas = unión de las claves de primer nivel (en orden de aparición, _id
// primero); cada documento es una fila y su JSON entero va aparte (vista JSON).
func mongoTable(docs []bson.Raw) *dbResult {
	r := &dbResult{HasRows: true, Rows: [][]any{}, Columns: []string{}, Docs: []string{}}
	seen := map[string]bool{}
	els := make([][]bson.RawElement, len(docs))
	for i, d := range docs {
		e, _ := d.Elements()
		els[i] = e
		for _, x := range e {
			if k := x.Key(); !seen[k] {
				seen[k] = true
				r.Columns = append(r.Columns, k)
			}
		}
	}
	if i := slices.Index(r.Columns, "_id"); i > 0 {
		r.Columns = append([]string{"_id"}, slices.Delete(r.Columns, i, i+1)...)
	}
	idx := map[string]int{}
	for j, c := range r.Columns {
		idx[c] = j
	}
	for di, e := range els {
		row := make([]any, len(r.Columns))
		for _, x := range e {
			row[idx[x.Key()]] = mongoCell(x.Value())
		}
		r.Rows = append(r.Rows, row)
		r.Docs = append(r.Docs, mongoPretty(docs[di]))
	}
	return r
}

// mongoDocs lee hasta max documentos del cursor (Truncated si había más).
func mongoDocs(ctx context.Context, cur *mongo.Cursor, max int) (*dbResult, error) {
	defer cur.Close(context.Background())
	var docs []bson.Raw
	trunc := false
	for cur.Next(ctx) {
		if len(docs) >= max {
			trunc = true
			break
		}
		docs = append(docs, append(bson.Raw(nil), cur.Current...))
	}
	if err := cur.Err(); err != nil && !trunc {
		return nil, err
	}
	r := mongoTable(docs)
	r.Truncated = trunc
	return r, nil
}

func mongoDocResult(d bson.Raw) *dbResult {
	p := mongoPretty(d)
	t := p
	if len(t) > 20000 {
		t = t[:20000] + "\n… (entero en la vista JSON)"
	}
	return &dbResult{Text: t, Docs: []string{p}}
}

// ---------------------------------------------------------------- ejecutar

func dbMongo(ctx context.Context, s *dbSess, stmt string, max int) (*dbResult, error) {
	op, err := parseMongo(stmt)
	if err != nil {
		return nil, err
	}
	if s.ro {
		if why := mongoROBlock(stmt); why != "" {
			return nil, errors.New(why)
		}
	}
	if op.Explain {
		plan, err := mongoExplainOp(ctx, s, op)
		if err != nil {
			return nil, err
		}
		return mongoPlanResult(plan), nil
	}
	cli := s.mg.cli
	db := cli.Database(s.mg.db)
	switch op.Kind {
	case "show":
		if op.Word == "dbs" {
			res, err := cli.ListDatabases(ctx, bson.D{}, options.ListDatabases().SetAuthorizedDatabases(true))
			if err != nil {
				return nil, err
			}
			r := &dbResult{HasRows: true, Columns: []string{"base", "tamaño"}, Rows: [][]any{}}
			for _, d := range res.Databases {
				r.Rows = append(r.Rows, []any{d.Name, mgBytes(d.SizeOnDisk)})
			}
			return r, nil
		}
		names, err := db.ListCollectionNames(ctx, bson.D{}, options.ListCollections().SetAuthorizedCollections(true))
		if err != nil {
			return nil, err
		}
		sort.Strings(names)
		r := &dbResult{HasRows: true, Columns: []string{"colección"}, Rows: [][]any{}}
		for _, n := range names {
			r.Rows = append(r.Rows, []any{n})
		}
		return r, nil
	case "use":
		if op.Word == "" || strings.ContainsAny(op.Word, "/\\. \"$") {
			return nil, errors.New("nombre de base no válido")
		}
		s.mg.db = op.Word
		return &dbResult{Text: "ahora en la base " + op.Word}, nil
	case "command":
		target := db
		if op.Admin {
			target = cli.Database("admin")
		}
		raw, err := target.RunCommand(ctx, op.Args[0].Document()).Raw()
		if err != nil {
			return nil, err
		}
		return mongoDocResult(raw), nil
	}
	if op.Coll == "" {
		switch op.Method {
		case "getCollectionNames":
			return dbMongo(ctx, s, "show collections", max)
		case "stats":
			raw, err := db.RunCommand(ctx, bson.D{{Key: "dbStats", Value: 1}}).Raw()
			if err != nil {
				return nil, err
			}
			return mongoDocResult(raw), nil
		case "dropDatabase":
			if err := db.Drop(ctx); err != nil {
				return nil, err
			}
			return &dbResult{Text: "base " + s.mg.db + " borrada"}, nil
		}
		return nil, fmt.Errorf("db.%s no disponible", op.Method)
	}
	coll := db.Collection(op.Coll)
	first := func() (bson.Raw, error) { return op.doc(0) }
	switch op.Method {
	case "find":
		filter, err := first()
		if err != nil {
			return nil, err
		}
		lim := max
		o := options.Find()
		if op.HasLimit && op.Limit > 0 && op.Limit <= int64(max) {
			lim = int(op.Limit)
			o.SetLimit(op.Limit)
		} else {
			o.SetLimit(int64(max) + 1)
		}
		if op.Skip > 0 {
			o.SetSkip(op.Skip)
		}
		if op.Sort != nil {
			o.SetSort(op.Sort)
		}
		if op.Proj != nil {
			o.SetProjection(op.Proj)
		}
		cur, err := coll.Find(ctx, filter, o)
		if err != nil {
			return nil, err
		}
		return mongoDocs(ctx, cur, lim)
	case "findOne":
		filter, err := first()
		if err != nil {
			return nil, err
		}
		o := options.FindOne()
		if op.Skip > 0 {
			o.SetSkip(op.Skip)
		}
		if op.Sort != nil {
			o.SetSort(op.Sort)
		}
		if op.Proj != nil {
			o.SetProjection(op.Proj)
		}
		raw, err := coll.FindOne(ctx, filter, o).Raw()
		if errors.Is(err, mongo.ErrNoDocuments) {
			return &dbResult{Text: mongoNoDocument}, nil
		}
		if err != nil {
			return nil, err
		}
		return mongoTable([]bson.Raw{raw}), nil
	case "countDocuments", "count":
		filter, err := first()
		if err != nil {
			return nil, err
		}
		n, err := coll.CountDocuments(ctx, filter)
		if err != nil {
			return nil, err
		}
		return &dbResult{Text: strconv.FormatInt(n, 10), HasRows: true, Columns: []string{"documentos"}, Rows: [][]any{{strconv.FormatInt(n, 10)}}}, nil
	case "estimatedDocumentCount":
		n, err := coll.EstimatedDocumentCount(ctx)
		if err != nil {
			return nil, err
		}
		return &dbResult{Text: strconv.FormatInt(n, 10), HasRows: true, Columns: []string{"documentos (estimación)"}, Rows: [][]any{{strconv.FormatInt(n, 10)}}}, nil
	case "distinct":
		if len(op.Args) == 0 || op.Args[0].Type != bson.TypeString {
			return nil, errors.New("distinct(\"campo\", {filtro})")
		}
		f, err := op.doc(1)
		if err != nil {
			return nil, err
		}
		field := op.Args[0].StringValue()
		arr, err := coll.Distinct(ctx, field, f).Raw()
		if err != nil {
			return nil, err
		}
		vals, _ := arr.Values()
		r := &dbResult{HasRows: true, Columns: []string{field}, Rows: [][]any{}}
		for _, v := range vals {
			if len(r.Rows) >= max {
				r.Truncated = true
				break
			}
			r.Rows = append(r.Rows, []any{mongoCell(v)})
		}
		return r, nil
	case "aggregate":
		pipe, err := mongoStages(op)
		if err != nil {
			return nil, err
		}
		cur, err := coll.Aggregate(ctx, pipe)
		if err != nil {
			return nil, err
		}
		return mongoDocs(ctx, cur, max)
	case "insertOne":
		if len(op.Args) != 1 {
			return nil, errors.New("insertOne({documento})")
		}
		d, err := first()
		if err != nil {
			return nil, err
		}
		res, err := coll.InsertOne(ctx, d)
		if err != nil {
			return nil, err
		}
		return &dbResult{Affected: 1, Text: "insertado 1 documento · _id: " + mongoShort(mongoIDValue(res.InsertedID), 80)}, nil
	case "insertMany":
		if len(op.Args) == 0 {
			return nil, errors.New("insertMany([{…}, {…}])")
		}
		docs, err := mongoArrayDocs(op.Args[0])
		if err != nil {
			return nil, errors.New("insertMany([{…}, {…}]): " + err.Error())
		}
		if len(docs) == 0 {
			return nil, errors.New("insertMany: la lista está vacía")
		}
		res, err := coll.InsertMany(ctx, []any(docs))
		if err != nil {
			return nil, err
		}
		return &dbResult{Affected: int64(len(res.InsertedIDs)), Text: fmt.Sprintf("insertados %d documento(s)", len(res.InsertedIDs))}, nil
	case "updateOne", "updateMany", "replaceOne":
		filter, err := first()
		if err != nil {
			return nil, err
		}
		if len(op.Args) < 2 {
			return nil, fmt.Errorf("%s({filtro}, {cambios})", op.Method)
		}
		upsert := false
		if len(op.Args) > 2 {
			o, err := op.doc(2)
			if err != nil {
				return nil, err
			}
			if v, err := o.LookupErr("upsert"); err == nil {
				upsert, _ = v.BooleanOK()
			}
		}
		var upd any
		switch op.Args[1].Type {
		case bson.TypeEmbeddedDocument:
			upd = op.Args[1].Document()
		case bson.TypeArray:
			if op.Method == "replaceOne" {
				return nil, errors.New("replaceOne: el segundo argumento es el documento nuevo {…}")
			}
			if upd, err = mongoArrayDocs(op.Args[1]); err != nil {
				return nil, err
			}
		default:
			return nil, fmt.Errorf("%s: el segundo argumento tiene que ser {…} (o una lista de etapas)", op.Method)
		}
		var res *mongo.UpdateResult
		switch op.Method {
		case "updateOne":
			res, err = coll.UpdateOne(ctx, filter, upd, options.UpdateOne().SetUpsert(upsert))
		case "updateMany":
			res, err = coll.UpdateMany(ctx, filter, upd, options.UpdateMany().SetUpsert(upsert))
		default:
			res, err = coll.ReplaceOne(ctx, filter, upd, options.Replace().SetUpsert(upsert))
		}
		if err != nil {
			return nil, err
		}
		t := fmt.Sprintf("coinciden %d · modificados %d", res.MatchedCount, res.ModifiedCount)
		if res.UpsertedCount > 0 {
			t += " · insertado (upsert) _id: " + mongoShort(mongoIDValue(res.UpsertedID), 80)
		}
		return &dbResult{Affected: res.ModifiedCount + res.UpsertedCount, Text: t}, nil
	case "deleteOne", "deleteMany":
		filter, err := first()
		if err != nil {
			return nil, err
		}
		var res *mongo.DeleteResult
		if op.Method == "deleteOne" {
			res, err = coll.DeleteOne(ctx, filter)
		} else {
			res, err = coll.DeleteMany(ctx, filter)
		}
		if err != nil {
			return nil, err
		}
		return &dbResult{Affected: res.DeletedCount, Text: fmt.Sprintf("borrados %d documento(s)", res.DeletedCount)}, nil
	case "getIndexes":
		cur, err := coll.Indexes().List(ctx)
		if err != nil {
			return nil, err
		}
		return mongoDocs(ctx, cur, max)
	case "createIndex":
		keys, err := first()
		if err != nil || len(op.Args) == 0 {
			return nil, errors.New("createIndex({campo: 1}, {unique: true, name: \"…\"})")
		}
		io := options.Index()
		if len(op.Args) > 1 {
			o, err := op.doc(1)
			if err != nil {
				return nil, err
			}
			if v, err := o.LookupErr("unique"); err == nil {
				b, _ := v.BooleanOK()
				io.SetUnique(b)
			}
			if v, err := o.LookupErr("name"); err == nil {
				if n, ok := v.StringValueOK(); ok {
					io.SetName(n)
				}
			}
		}
		name, err := coll.Indexes().CreateOne(ctx, mongo.IndexModel{Keys: keys, Options: io})
		if err != nil {
			return nil, err
		}
		return &dbResult{Text: "índice creado: " + name}, nil
	case "dropIndex":
		if len(op.Args) != 1 || op.Args[0].Type != bson.TypeString {
			return nil, errors.New("dropIndex(\"nombre_del_índice\")")
		}
		if err := coll.Indexes().DropOne(ctx, op.Args[0].StringValue()); err != nil {
			return nil, err
		}
		return &dbResult{Text: "índice borrado: " + op.Args[0].StringValue()}, nil
	case "drop":
		if err := coll.Drop(ctx); err != nil {
			return nil, err
		}
		return &dbResult{Text: "colección " + op.Coll + " borrada"}, nil
	}
	return nil, fmt.Errorf("%s no disponible", op.Method)
}

// mongoIDValue: el _id que devuelve el driver como RawValue (para enseñarlo).
func mongoIDValue(id any) bson.RawValue {
	t, b, err := bson.MarshalValue(id)
	if err != nil {
		return bson.RawValue{Type: bson.TypeNull}
	}
	return bson.RawValue{Type: t, Value: b}
}

// mongoArrayDocs: una lista [{…}, …] del shell, documento a documento.
func mongoArrayDocs(v bson.RawValue) (bson.A, error) {
	arr, ok := v.ArrayOK()
	if !ok {
		return nil, errors.New("hace falta una lista [{…}, …]")
	}
	vals, _ := arr.Values()
	out := bson.A{}
	for i, x := range vals {
		d, ok := x.DocumentOK()
		if !ok {
			return nil, fmt.Errorf("el elemento %d de la lista no es un documento", i+1)
		}
		out = append(out, d)
	}
	return out, nil
}

func mongoStages(op *mongoOp) (bson.A, error) {
	if len(op.Args) == 0 {
		return bson.A{}, nil
	}
	p, err := mongoArrayDocs(op.Args[0])
	if err != nil {
		return nil, errors.New("aggregate([{$match: {…}}, {$group: {…}}]): " + err.Error())
	}
	return p, nil
}

func mgBytes(n int64) string {
	switch {
	case n >= 1<<30:
		return fmt.Sprintf("%.1f GB", float64(n)/(1<<30))
	case n >= 1<<20:
		return fmt.Sprintf("%.1f MB", float64(n)/(1<<20))
	case n >= 1<<10:
		return fmt.Sprintf("%.1f KB", float64(n)/(1<<10))
	}
	return fmt.Sprintf("%d B", n)
}

// ---------------------------------------------------------------- árbol

type mongoIndexInfo struct {
	Name   string `json:"name"`
	Def    string `json:"def"`
	Unique bool   `json:"unique"`
}

type mongoCollInfo struct {
	Name    string           `json:"name"`
	Kind    string           `json:"kind"`  // collection | view | timeseries
	Count   int64            `json:"count"` // estimación (-1 = sin pedir)
	Indexes []mongoIndexInfo `json:"indexes"`
}

type mongoDBInfo struct {
	Name        string          `json:"name"`
	Collections []mongoCollInfo `json:"collections"`
	Error       string          `json:"error,omitempty"`
}

// mongoDBOrder: la base actual primero, luego por nombre y admin/config/local al final.
func mongoDBOrder(names []string, cur string) []string {
	sys := map[string]bool{"admin": true, "config": true, "local": true}
	out := slices.Clone(names)
	if !slices.Contains(out, cur) {
		out = append(out, cur)
	}
	sort.SliceStable(out, func(i, j int) bool {
		a, b := out[i], out[j]
		if (a == cur) != (b == cur) {
			return a == cur
		}
		if sys[a] != sys[b] {
			return !sys[a]
		}
		return a < b
	})
	return out
}

func mongoSchema(ctx context.Context, s *dbSess) (any, error) {
	cli := s.mg.cli
	names, err := cli.ListDatabaseNames(ctx, bson.D{}, options.ListDatabases().SetAuthorizedDatabases(true).SetNameOnly(true))
	if err != nil {
		names = nil // sin permiso de listDatabases: sólo la base de la conexión
	}
	out := []mongoDBInfo{}
	total, detailed, trunc := 0, 0, false
	for _, dn := range mongoDBOrder(names, s.mg.db) {
		if trunc {
			break
		}
		info := mongoDBInfo{Name: dn, Collections: []mongoCollInfo{}}
		db := cli.Database(dn)
		specs, err := db.ListCollectionSpecifications(ctx, bson.D{}, options.ListCollections().SetAuthorizedCollections(true))
		if err != nil {
			info.Error = mongoErr(err).Error()
			out = append(out, info)
			continue
		}
		sort.Slice(specs, func(i, j int) bool { return specs[i].Name < specs[j].Name })
		for _, sp := range specs {
			if total >= mongoTreeMax {
				trunc = true
				break
			}
			total++
			c := mongoCollInfo{Name: sp.Name, Kind: firstNon(sp.Type, "collection"), Count: -1, Indexes: []mongoIndexInfo{}}
			if c.Kind == "collection" && detailed < mongoDetailMax {
				detailed++
				cctx, cancel := context.WithTimeout(ctx, 3*time.Second)
				coll := db.Collection(sp.Name)
				if n, err := coll.EstimatedDocumentCount(cctx); err == nil {
					c.Count = n
				}
				if ix, err := coll.Indexes().ListSpecifications(cctx); err == nil {
					for _, x := range ix {
						def := mongoShort(bson.RawValue{Type: bson.TypeEmbeddedDocument, Value: x.KeysDocument}, 200)
						c.Indexes = append(c.Indexes, mongoIndexInfo{Name: x.Name, Def: def, Unique: x.Unique != nil && *x.Unique || x.Name == "_id_"})
					}
				}
				cancel()
			}
			info.Collections = append(info.Collections, c)
		}
		out = append(out, info)
	}
	return map[string]any{"kind": "mongo", "database": s.mg.db, "dbs": out, "truncated": trunc, "read_only": s.ro}, nil
}

// ---------------------------------------------------------------- Datos (abrir una colección)

// mongoRows: una página de documentos (skip/limit); el filtro es un documento del shell.
func mongoRows(ctx context.Context, s *dbSess, p dbRowsParams, lim int) (*dbResult, error) {
	coll := s.mg.cli.Database(firstNon(p.Schema, s.mg.db)).Collection(p.Table)
	filter, err := mongoDoc(p.Where)
	if err != nil {
		return nil, fmt.Errorf("filtro: %v (p. ej. {edad: {$gt: 30}})", err)
	}
	o := options.Find().SetSkip(int64(max(0, p.Offset))).SetLimit(int64(lim) + 1)
	if p.Order != "" {
		dir := 1
		if p.Desc {
			dir = -1
		}
		o.SetSort(bson.D{{Key: p.Order, Value: dir}})
	}
	cur, err := coll.Find(ctx, filter, o)
	if err != nil {
		return nil, err
	}
	return mongoDocs(ctx, cur, lim)
}

// ---------------------------------------------------------------- explain (sin ejecutar)

// mongoExplainCmd: el comando explain (modo queryPlanner: no ejecuta, tampoco las escrituras).
func mongoExplainCmd(op *mongoOp) (bson.D, error) {
	if op.Kind != "method" || op.Coll == "" {
		return nil, errors.New("explain sirve para find, findOne, countDocuments, distinct, aggregate, update y delete sobre una colección")
	}
	f, ferr := op.doc(0)
	var inner bson.D
	switch op.Method {
	case "find", "findOne":
		if ferr != nil {
			return nil, ferr
		}
		inner = bson.D{{Key: "find", Value: op.Coll}, {Key: "filter", Value: f}}
		if op.Sort != nil {
			inner = append(inner, bson.E{Key: "sort", Value: op.Sort})
		}
		if op.Proj != nil {
			inner = append(inner, bson.E{Key: "projection", Value: op.Proj})
		}
		if op.Skip > 0 {
			inner = append(inner, bson.E{Key: "skip", Value: op.Skip})
		}
		if op.Method == "findOne" {
			inner = append(inner, bson.E{Key: "limit", Value: int64(1)})
		} else if op.HasLimit && op.Limit > 0 {
			inner = append(inner, bson.E{Key: "limit", Value: op.Limit})
		}
	case "countDocuments", "count":
		if ferr != nil {
			return nil, ferr
		}
		inner = bson.D{{Key: "count", Value: op.Coll}, {Key: "query", Value: f}}
	case "distinct":
		if len(op.Args) == 0 || op.Args[0].Type != bson.TypeString {
			return nil, errors.New("distinct(\"campo\", {filtro})")
		}
		q, err := op.doc(1)
		if err != nil {
			return nil, err
		}
		inner = bson.D{{Key: "distinct", Value: op.Coll}, {Key: "key", Value: op.Args[0].StringValue()}, {Key: "query", Value: q}}
	case "aggregate":
		p, err := mongoStages(op)
		if err != nil {
			return nil, err
		}
		inner = bson.D{{Key: "aggregate", Value: op.Coll}, {Key: "pipeline", Value: p}, {Key: "cursor", Value: bson.D{}}}
	case "updateOne", "updateMany", "replaceOne":
		if ferr != nil {
			return nil, ferr
		}
		if len(op.Args) < 2 {
			return nil, fmt.Errorf("%s({filtro}, {cambios})", op.Method)
		}
		var u any = op.Args[1]
		if op.Args[1].Type == bson.TypeArray {
			a, err := mongoArrayDocs(op.Args[1])
			if err != nil {
				return nil, err
			}
			u = a
		}
		inner = bson.D{{Key: "update", Value: op.Coll}, {Key: "updates", Value: bson.A{bson.D{{Key: "q", Value: f}, {Key: "u", Value: u}, {Key: "multi", Value: op.Method == "updateMany"}}}}}
	case "deleteOne", "deleteMany":
		if ferr != nil {
			return nil, ferr
		}
		lim := 0
		if op.Method == "deleteOne" {
			lim = 1
		}
		inner = bson.D{{Key: "delete", Value: op.Coll}, {Key: "deletes", Value: bson.A{bson.D{{Key: "q", Value: f}, {Key: "limit", Value: lim}}}}}
	default:
		return nil, fmt.Errorf("%s no tiene plan: explain sirve para find, findOne, countDocuments, distinct, aggregate, update y delete", op.Method)
	}
	return bson.D{{Key: "explain", Value: inner}, {Key: "verbosity", Value: "queryPlanner"}}, nil
}

func mongoExplainOp(ctx context.Context, s *dbSess, op *mongoOp) (dbPlan, error) {
	cmd, err := mongoExplainCmd(op)
	if err != nil {
		return dbPlan{}, err
	}
	raw, err := s.mg.cli.Database(s.mg.db).RunCommand(ctx, cmd).Raw()
	if err != nil {
		return dbPlan{}, err
	}
	b, err := bson.MarshalExtJSON(raw, false, false)
	if err != nil {
		return dbPlan{}, err
	}
	var m map[string]any
	if err := json.Unmarshal(b, &m); err != nil {
		return dbPlan{}, err
	}
	return mongoPlan(m)
}

// mongoFind busca en profundidad el primer objeto que tenga la clave k.
func mongoFind(v any, k string, depth int) map[string]any {
	if depth > 8 {
		return nil
	}
	switch x := v.(type) {
	case map[string]any:
		if _, ok := x[k]; ok {
			return x
		}
		keys := make([]string, 0, len(x))
		for kk := range x {
			keys = append(keys, kk)
		}
		sort.Strings(keys)
		for _, kk := range keys {
			if m := mongoFind(x[kk], k, depth+1); m != nil {
				return m
			}
		}
	case []any:
		for _, e := range x {
			if m := mongoFind(e, k, depth+1); m != nil {
				return m
			}
		}
	}
	return nil
}

// mongoPlan: el plan ganador como árbol sangrado, con avisos (COLLSCAN, ordenar en memoria).
func mongoPlan(m map[string]any) (dbPlan, error) {
	qp := mongoFind(m, "winningPlan", 0)
	if qp == nil {
		return dbPlan{}, errors.New("el servidor no devolvió plan (queryPlanner)")
	}
	wp, _ := qp["winningPlan"].(map[string]any)
	if q, ok := wp["queryPlan"].(map[string]any); ok { // motor SBE
		wp = q
	}
	var p dbPlan
	stages := map[string]bool{}
	var walk func(n map[string]any, depth int)
	walk = func(n map[string]any, depth int) {
		st := jstr(n["stage"])
		stages[st] = true
		line := strings.Repeat("   ", depth)
		if depth > 0 {
			line += "→ "
		}
		line += st
		if ix := jstr(n["indexName"]); ix != "" {
			line += " con índice " + ix
		}
		if kp, ok := n["keyPattern"]; ok {
			b, _ := json.Marshal(kp)
			line += " " + string(b)
		}
		switch jstr(n["direction"]) {
		case "forward":
			line += " · hacia delante"
		case "backward":
			line += " · hacia atrás"
		}
		if f, ok := n["filter"]; ok {
			b, _ := json.Marshal(f)
			line += " · filtro: " + mgClip(string(b), 200)
		}
		if sp, ok := n["sortPattern"]; ok {
			b, _ := json.Marshal(sp)
			line += " · orden: " + string(b)
		}
		p.Lines = append(p.Lines, line)
		switch st {
		case "COLLSCAN":
			p.Hints = append(p.Hints, "recorre la colección entera (COLLSCAN): un índice sobre los campos del filtro la aligeraría")
		case "SORT":
			p.Hints = append(p.Hints, "ordena en memoria (SORT): un índice que siga el orden lo evitaría")
		}
		for _, k := range []string{"inputStage", "outerStage", "innerStage", "thenStage", "elseStage"} {
			if c, ok := n[k].(map[string]any); ok {
				walk(c, depth+1)
			}
		}
		if l, ok := n["inputStages"].([]any); ok {
			for _, c := range l {
				if cm, ok := c.(map[string]any); ok {
					walk(cm, depth+1)
				}
			}
		}
	}
	walk(wp, 0)
	// aggregate: las etapas que siguen a la consulta inicial
	if st, ok := m["stages"].([]any); ok {
		for _, e := range st {
			if em, ok := e.(map[string]any); ok {
				for k := range em {
					if k != "$cursor" && strings.HasPrefix(k, "$") {
						p.Lines = append(p.Lines, "→ etapa "+k)
					}
				}
			}
		}
	}
	rejected := 0
	if r, ok := qp["rejectedPlans"].([]any); ok {
		rejected = len(r)
	}
	weight := "ligera"
	switch {
	case stages["COLLSCAN"]:
		weight = "pesada si la colección es grande"
	case stages["SORT"]:
		weight = "media"
	}
	p.Summary = fmt.Sprintf("Plan elegido: %s · %s · %d plan(es) descartado(s) · %s (queryPlanner, sin ejecutar)",
		jstr(wp["stage"]), firstNon(jstr(qp["namespace"]), "?"), rejected, weight)
	return p, nil
}

func mongoPlanResult(plan dbPlan) *dbResult {
	r := &dbResult{Columns: []string{"Plan (sin ejecutar la consulta)"}, HasRows: true, Rows: [][]any{}}
	for _, l := range plan.Lines {
		r.Rows = append(r.Rows, []any{l})
	}
	for _, h := range plan.Hints {
		r.Rows = append(r.Rows, []any{"⚠ " + h})
	}
	r.Summary = plan.Summary
	return r
}

// mongoExplain: «⚡ Explain (coste)» del editor (sin ejecutar la orden).
func mongoExplain(s *dbSess, stmt string) (*dbResult, error) {
	op, err := parseMongo(stmt)
	if err != nil {
		return &dbResult{Error: err.Error()}, nil
	}
	s.run.Lock()
	defer s.run.Unlock()
	ctx, done := s.begin(time.Minute)
	defer done()
	t0 := time.Now()
	plan, err := mongoExplainOp(ctx, s, op)
	if err != nil {
		return &dbResult{Error: mongoErr(err).Error(), Ms: time.Since(t0).Milliseconds()}, nil
	}
	r := mongoPlanResult(plan)
	r.Ms = time.Since(t0).Milliseconds()
	return r, nil
}
