package main

// Cliente de APIs (al estilo Thunder Client). Las peticiones las hace este nodo con net/http
// (sin dependencias); si estoy de invitado, las hace el anfitrión por /room/app con el permiso
// "net" (así nadie usa la red del anfitrión sin su permiso). Las colecciones y los entornos viven
// en <proyecto>/.colabide/http/colecciones.json (se comparten en la sala y entran en Git); los
// valores secretos, en env.local.json junto a él (que no debería subirse). El historial es de
// cada uno: <datos>/http-history.json.

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"mime/multipart"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"sync"
	"syscall"
	"time"
	"unicode/utf8"

	"colabide/go/ipc"
	"colabide/go/session"
)

const (
	apiMaxBody    = 2 << 20 // lo que se muestra de una respuesta
	apiMaxHistory = 50
	apiTimeout    = 30 * time.Second
)

type apiKV struct {
	K  string `json:"k"`
	V  string `json:"v"`
	On bool   `json:"on"`
}

type apiAuth struct {
	Type  string `json:"type,omitempty"` // none | bearer | basic | apikey
	Token string `json:"token,omitempty"`
	User  string `json:"user,omitempty"`
	Pass  string `json:"pass,omitempty"`
	Key   string `json:"key,omitempty"`
	Value string `json:"value,omitempty"`
	In    string `json:"in,omitempty"` // header | query
}

type apiReq struct {
	ID        string  `json:"id,omitempty"`
	Name      string  `json:"name,omitempty"`
	Method    string  `json:"method"`
	URL       string  `json:"url"`
	Params    []apiKV `json:"params,omitempty"`
	Headers   []apiKV `json:"headers,omitempty"`
	BodyType  string  `json:"body_type,omitempty"` // none | json | text | xml | form | multipart
	Body      string  `json:"body,omitempty"`
	Form      []apiKV `json:"form,omitempty"`
	Auth      apiAuth `json:"auth,omitempty"`
	TimeoutMS int     `json:"timeout_ms,omitempty"`
}

type apiResp struct {
	Status      int         `json:"status"`
	StatusText  string      `json:"status_text"`
	TimeMS      int64       `json:"time_ms"`
	Size        int64       `json:"size"`
	Headers     [][2]string `json:"headers"`
	Body        string      `json:"body"`
	Truncated   bool        `json:"truncated,omitempty"`
	Binary      bool        `json:"binary,omitempty"`
	ContentType string      `json:"content_type,omitempty"`
	FinalURL    string      `json:"final_url,omitempty"`
}

type apiCollection struct {
	Name     string   `json:"name"`
	Requests []apiReq `json:"requests"`
}

type apiEnv struct {
	Name string            `json:"name"`
	Vars map[string]string `json:"vars"`
}

type apiStore struct {
	Collections  []apiCollection `json:"collections"`
	Environments []apiEnv        `json:"environments"`
	Active       string          `json:"active,omitempty"`
	// Local: secretos de este equipo (env.local.json). Sólo entre el anfitrión y su ventana;
	// nunca se escriben en colecciones.json ni salen a los invitados.
	Local map[string]map[string]string `json:"local,omitempty"`
}

// ---------- variables ----------

var apiVarRe = regexp.MustCompile(`\{\{\s*([A-Za-z0-9_.\-]+)\s*\}\}`)

func apiSubst(s string, vars map[string]string) string {
	if len(vars) == 0 || !strings.Contains(s, "{{") {
		return s
	}
	return apiVarRe.ReplaceAllStringFunc(s, func(m string) string {
		k := apiVarRe.FindStringSubmatch(m)[1]
		if v, ok := vars[k]; ok {
			return v
		}
		return m
	})
}

func (r apiReq) resolved(vars map[string]string) apiReq {
	s := func(x string) string { return apiSubst(x, vars) }
	kv := func(in []apiKV) []apiKV {
		out := make([]apiKV, 0, len(in))
		for _, p := range in {
			out = append(out, apiKV{K: s(p.K), V: s(p.V), On: p.On})
		}
		return out
	}
	r.URL, r.Body = s(r.URL), s(r.Body)
	r.Params, r.Headers, r.Form = kv(r.Params), kv(r.Headers), kv(r.Form)
	a := r.Auth
	a.Token, a.User, a.Pass, a.Key, a.Value = s(a.Token), s(a.User), s(a.Pass), s(a.Key), s(a.Value)
	r.Auth = a
	return r
}

// ---------- envío ----------

// apiBuild: la petición HTTP (sin enviar).
func apiBuild(ctx context.Context, r apiReq) (*http.Request, error) {
	raw := strings.TrimSpace(r.URL)
	if raw == "" {
		return nil, errors.New("falta la URL")
	}
	if !strings.Contains(raw, "://") {
		raw = "http://" + raw
	}
	u, err := url.Parse(raw)
	if err != nil {
		return nil, fmt.Errorf("URL inválida: %v", err)
	}
	if u.Scheme != "http" && u.Scheme != "https" {
		return nil, errors.New("sólo http y https")
	}
	q := u.Query()
	for _, p := range r.Params {
		if p.On && p.K != "" {
			q.Add(p.K, p.V)
		}
	}
	if r.Auth.Type == "apikey" && r.Auth.In == "query" && r.Auth.Key != "" {
		q.Set(r.Auth.Key, r.Auth.Value)
	}
	u.RawQuery = q.Encode()
	method := strings.ToUpper(strings.TrimSpace(r.Method))
	if method == "" {
		method = "GET"
	}
	var body io.Reader
	ctype := ""
	switch r.BodyType {
	case "json":
		body, ctype = strings.NewReader(r.Body), "application/json"
	case "xml":
		body, ctype = strings.NewReader(r.Body), "application/xml"
	case "text":
		body, ctype = strings.NewReader(r.Body), "text/plain; charset=utf-8"
	case "form":
		f := url.Values{}
		for _, p := range r.Form {
			if p.On && p.K != "" {
				f.Add(p.K, p.V)
			}
		}
		body, ctype = strings.NewReader(f.Encode()), "application/x-www-form-urlencoded"
	case "multipart":
		var b bytes.Buffer
		w := multipart.NewWriter(&b)
		for _, p := range r.Form {
			if p.On && p.K != "" {
				_ = w.WriteField(p.K, p.V)
			}
		}
		_ = w.Close()
		body, ctype = &b, w.FormDataContentType()
	}
	req, err := http.NewRequestWithContext(ctx, method, u.String(), body)
	if err != nil {
		return nil, err
	}
	req.Header.Set("User-Agent", "ColabIDE")
	if ctype != "" {
		req.Header.Set("Content-Type", ctype)
	}
	switch r.Auth.Type {
	case "bearer":
		req.Header.Set("Authorization", "Bearer "+r.Auth.Token)
	case "basic":
		req.SetBasicAuth(r.Auth.User, r.Auth.Pass)
	case "apikey":
		if r.Auth.In != "query" && r.Auth.Key != "" {
			req.Header.Set(r.Auth.Key, r.Auth.Value)
		}
	}
	for _, h := range r.Headers {
		if h.On && h.K != "" {
			req.Header.Set(h.K, h.V)
		}
	}
	return req, nil
}

type apiGuestKey struct{}

// apiGuestCtx marca una petición de invitado: no puede ir a direcciones de enlace local
// (169.254.x: metadatos de la nube con credenciales) ni a multidifusión/no especificadas.
func apiGuestCtx(ctx context.Context) context.Context {
	return context.WithValue(ctx, apiGuestKey{}, true)
}

func apiDialGuard(ctx context.Context, network, addr string) (net.Conn, error) {
	d := &net.Dialer{Timeout: 15 * time.Second}
	if ctx.Value(apiGuestKey{}) == true {
		d.Control = func(_, address string, _ syscall.RawConn) error {
			host, _, _ := net.SplitHostPort(address)
			if apiGuestBlocked(net.ParseIP(host)) {
				return fmt.Errorf("un invitado no puede pedir a %s (red local o interna del anfitrión)", host)
			}
			return nil
		}
	}
	return d.DialContext(ctx, network, addr)
}

// apiGuestNets: lo que un invitado nunca alcanza a través del anfitrión: su propia
// máquina, su red privada, CGNAT/Tailscale, NAT64, enlace local (metadatos de la nube)…
var apiGuestNets = func() []*net.IPNet {
	var out []*net.IPNet
	for _, c := range []string{"0.0.0.0/8", "10.0.0.0/8", "100.64.0.0/10", "127.0.0.0/8", "169.254.0.0/16", "172.16.0.0/12",
		"192.0.0.0/24", "192.168.0.0/16", "198.18.0.0/15", "224.0.0.0/4", "240.0.0.0/4",
		"::/128", "::1/128", "64:ff9b::/96", "64:ff9b:1::/48", "fc00::/7", "fe80::/10", "ff00::/8"} {
		_, n, _ := net.ParseCIDR(c)
		out = append(out, n)
	}
	return out
}()

func apiGuestBlocked(ip net.IP) bool {
	if ip == nil {
		return true
	}
	if v4 := ip.To4(); v4 != nil {
		ip = v4 // ::ffff:a.b.c.d se mira como IPv4
	}
	for _, n := range apiGuestNets {
		if n.Contains(ip) {
			return true
		}
	}
	return false
}

// apiGuestClient: sin proxy (el proxy del anfitrión alcanzaría su red interna) y sin
// seguir redirecciones a otro sitio sin pasar otra vez por el filtro (lo hace el Dial).
var apiGuestClient = &http.Client{
	Transport: &http.Transport{Proxy: nil, DialContext: apiDialGuard, ForceAttemptHTTP2: true,
		MaxIdleConns: 10, IdleConnTimeout: 30 * time.Second, TLSHandshakeTimeout: 10 * time.Second},
	CheckRedirect: func(req *http.Request, via []*http.Request) error {
		if len(via) >= 5 {
			return errors.New("demasiadas redirecciones")
		}
		return nil
	},
}

var apiClient = &http.Client{
	Transport: &http.Transport{Proxy: http.ProxyFromEnvironment, DialContext: apiDialGuard, ForceAttemptHTTP2: true,
		MaxIdleConns: 20, IdleConnTimeout: 90 * time.Second, TLSHandshakeTimeout: 10 * time.Second},
	CheckRedirect: func(req *http.Request, via []*http.Request) error {
		if len(via) >= 10 {
			return errors.New("demasiadas redirecciones")
		}
		return nil
	},
}

func apiDo(ctx context.Context, r apiReq) (*apiResp, error) {
	t := apiTimeout
	if r.TimeoutMS > 0 {
		t = time.Duration(r.TimeoutMS) * time.Millisecond
	}
	ctx, cancel := context.WithTimeout(ctx, t)
	defer cancel()
	req, err := apiBuild(ctx, r)
	if err != nil {
		return nil, err
	}
	start := time.Now()
	cl := apiClient
	if req.Context().Value(apiGuestKey{}) == true {
		cl = apiGuestClient
	}
	res, err := cl.Do(req)
	if err != nil {
		if errors.Is(ctx.Err(), context.DeadlineExceeded) {
			return nil, fmt.Errorf("sin respuesta en %v", t)
		}
		if errors.Is(ctx.Err(), context.Canceled) {
			return nil, errors.New("cancelada")
		}
		return nil, err
	}
	defer res.Body.Close()
	var buf bytes.Buffer
	n, _ := io.CopyN(&buf, res.Body, apiMaxBody)
	rest, _ := io.Copy(io.Discard, res.Body)
	out := &apiResp{
		Status: res.StatusCode, StatusText: http.StatusText(res.StatusCode),
		TimeMS: time.Since(start).Milliseconds(), Size: n + rest, Truncated: rest > 0,
		ContentType: res.Header.Get("Content-Type"), FinalURL: res.Request.URL.String(),
	}
	keys := make([]string, 0, len(res.Header))
	for k := range res.Header {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	for _, k := range keys {
		for _, v := range res.Header[k] {
			out.Headers = append(out.Headers, [2]string{k, v})
		}
	}
	b := buf.Bytes()
	switch {
	case !utf8.Valid(b):
		out.Binary = true
	case strings.Contains(out.ContentType, "json") || (len(b) > 0 && (b[0] == '{' || b[0] == '[')):
		var pretty bytes.Buffer
		if !out.Truncated && json.Indent(&pretty, b, "", "  ") == nil {
			out.Body = pretty.String()
		} else {
			out.Body = string(b)
		}
	default:
		out.Body = string(b)
	}
	return out, nil
}

// ---------- curl ----------

// apiShellWords: divide como una shell (comillas simples, dobles y \, y \ + salto de línea).
func apiShellWords(s string) ([]string, error) {
	var out []string
	var cur strings.Builder
	in := false
	quote := rune(0)
	rs := []rune(s)
	for i := 0; i < len(rs); i++ {
		c := rs[i]
		switch {
		case quote == '\'':
			if c == '\'' {
				quote = 0
			} else {
				cur.WriteRune(c)
			}
		case quote == '"':
			if c == '"' {
				quote = 0
			} else if c == '\\' && i+1 < len(rs) && strings.ContainsRune("\"\\$`\n", rs[i+1]) {
				i++
				if rs[i] != '\n' {
					cur.WriteRune(rs[i])
				}
			} else {
				cur.WriteRune(c)
			}
		case c == '\'' || c == '"':
			quote, in = c, true
		case c == '\\':
			if i+1 < len(rs) {
				i++
				if rs[i] != '\n' && rs[i] != '\r' {
					cur.WriteRune(rs[i])
					in = true
				}
			}
		case c == ' ' || c == '\t' || c == '\n' || c == '\r':
			if in {
				out = append(out, cur.String())
				cur.Reset()
				in = false
			}
		default:
			cur.WriteRune(c)
			in = true
		}
	}
	if quote != 0 {
		return nil, errors.New("comillas sin cerrar")
	}
	if in {
		out = append(out, cur.String())
	}
	return out, nil
}

func apiFromCurl(text string) (apiReq, error) {
	w, err := apiShellWords(strings.TrimSpace(text))
	if err != nil {
		return apiReq{}, err
	}
	if len(w) == 0 || w[0] != "curl" {
		return apiReq{}, errors.New("no empieza por curl")
	}
	r := apiReq{Method: ""}
	var data []string
	get := false
	next := func(i *int) string {
		*i++
		if *i < len(w) {
			return w[*i]
		}
		return ""
	}
	for i := 1; i < len(w); i++ {
		a := w[i]
		// --opcion=valor
		if strings.HasPrefix(a, "--") && strings.Contains(a, "=") {
			k, v, _ := strings.Cut(a, "=")
			w = append(w[:i+1], append([]string{v}, w[i+1:]...)...)
			a = k
		}
		switch a {
		case "-X", "--request":
			r.Method = strings.ToUpper(next(&i))
		case "-H", "--header":
			k, v, _ := strings.Cut(next(&i), ":")
			k, v = strings.TrimSpace(k), strings.TrimSpace(v)
			if strings.EqualFold(k, "Authorization") && strings.HasPrefix(v, "Bearer ") {
				r.Auth = apiAuth{Type: "bearer", Token: strings.TrimPrefix(v, "Bearer ")}
				continue
			}
			if strings.EqualFold(k, "Content-Type") && strings.Contains(v, "json") {
				r.BodyType = "json"
				continue
			}
			r.Headers = append(r.Headers, apiKV{K: k, V: v, On: true})
		case "-d", "--data", "--data-raw", "--data-binary", "--data-ascii", "--data-urlencode":
			data = append(data, next(&i))
		case "--json":
			data = append(data, next(&i))
			r.BodyType = "json"
		case "-F", "--form":
			k, v, _ := strings.Cut(next(&i), "=")
			r.Form = append(r.Form, apiKV{K: k, V: v, On: true})
			r.BodyType = "multipart"
		case "-u", "--user":
			u, p, _ := strings.Cut(next(&i), ":")
			r.Auth = apiAuth{Type: "basic", User: u, Pass: p}
		case "-G", "--get":
			get = true
		case "-I", "--head":
			r.Method = "HEAD"
		case "--url":
			r.URL = next(&i)
		case "-A", "--user-agent", "-e", "--referer", "-b", "--cookie", "-o", "--output", "-m", "--max-time", "--connect-timeout", "-x", "--proxy":
			v := next(&i)
			switch a {
			case "-b", "--cookie":
				r.Headers = append(r.Headers, apiKV{K: "Cookie", V: v, On: true})
			case "-A", "--user-agent":
				r.Headers = append(r.Headers, apiKV{K: "User-Agent", V: v, On: true})
			case "-e", "--referer":
				r.Headers = append(r.Headers, apiKV{K: "Referer", V: v, On: true})
			}
		default:
			if !strings.HasPrefix(a, "-") && r.URL == "" {
				r.URL = a
			}
		}
	}
	if r.URL == "" {
		return apiReq{}, errors.New("falta la URL")
	}
	// Los parámetros de la URL, a la tabla.
	if u, err := url.Parse(r.URL); err == nil && u.RawQuery != "" {
		for _, kv := range strings.Split(u.RawQuery, "&") {
			k, v, _ := strings.Cut(kv, "=")
			k2, _ := url.QueryUnescape(k)
			v2, _ := url.QueryUnescape(v)
			r.Params = append(r.Params, apiKV{K: k2, V: v2, On: true})
		}
		u.RawQuery = ""
		r.URL = u.String()
	}
	if len(data) > 0 {
		joined := strings.Join(data, "&")
		if get {
			for _, kv := range strings.Split(joined, "&") {
				k, v, _ := strings.Cut(kv, "=")
				r.Params = append(r.Params, apiKV{K: k, V: v, On: true})
			}
		} else {
			if r.BodyType == "" {
				t := strings.TrimSpace(joined)
				if strings.HasPrefix(t, "{") || strings.HasPrefix(t, "[") {
					r.BodyType = "json"
				} else if strings.Contains(t, "=") && !strings.ContainsAny(t, " \n") {
					r.BodyType = "form"
					for _, kv := range strings.Split(t, "&") {
						k, v, _ := strings.Cut(kv, "=")
						k2, _ := url.QueryUnescape(k)
						v2, _ := url.QueryUnescape(v)
						r.Form = append(r.Form, apiKV{K: k2, V: v2, On: true})
					}
				} else {
					r.BodyType = "text"
				}
			}
			if r.BodyType != "form" {
				r.Body = joined
			}
			if r.Method == "" {
				r.Method = "POST"
			}
		}
	}
	if r.Method == "" {
		r.Method = "GET"
	}
	if r.BodyType == "" {
		r.BodyType = "none"
	}
	return r, nil
}

func apiShellQuote(s string) string {
	if s != "" && !strings.ContainsAny(s, " '\"\\$`!*?&;|<>(){}[]#~\t\n") {
		return s
	}
	return "'" + strings.ReplaceAll(s, "'", `'\''`) + "'"
}

func apiToCurl(r apiReq) (string, error) {
	req, err := apiBuild(context.Background(), r)
	if err != nil {
		return "", err
	}
	parts := []string{"curl"}
	if req.Method != "GET" {
		parts = append(parts, "-X", req.Method)
	}
	parts = append(parts, apiShellQuote(req.URL.String()))
	keys := make([]string, 0, len(req.Header))
	for k := range req.Header {
		if k != "User-Agent" {
			keys = append(keys, k)
		}
	}
	sort.Strings(keys)
	for _, k := range keys {
		for _, v := range req.Header[k] {
			parts = append(parts, "-H", apiShellQuote(k+": "+v))
		}
	}
	if req.Body != nil && r.BodyType != "multipart" {
		b, _ := io.ReadAll(req.Body)
		if len(b) > 0 {
			parts = append(parts, "--data-raw", apiShellQuote(string(b)))
		}
	}
	if r.BodyType == "multipart" {
		for _, p := range r.Form {
			if p.On {
				parts = append(parts, "-F", apiShellQuote(p.K+"="+p.V))
			}
		}
	}
	return strings.Join(parts, " "), nil
}

// ---------- importar (Postman v2, Thunder Client) ----------

func apiImport(text string) (*apiStore, error) {
	t := strings.TrimSpace(text)
	if strings.HasPrefix(t, "curl") {
		r, err := apiFromCurl(t)
		if err != nil {
			return nil, err
		}
		r.Name = r.Method + " " + r.URL
		return &apiStore{Collections: []apiCollection{{Name: "Importadas", Requests: []apiReq{r}}}}, nil
	}
	var v any
	if err := json.Unmarshal([]byte(t), &v); err != nil {
		return nil, errors.New("no es un curl ni un JSON de Postman o Thunder Client")
	}
	st := &apiStore{}
	switch x := v.(type) {
	case map[string]any:
		if info, ok := x["info"].(map[string]any); ok && strings.Contains(fmt.Sprint(info["schema"]), "postman") {
			c := apiCollection{Name: apiStr(info["name"])}
			postmanItems(x["item"], "", &c)
			st.Collections = append(st.Collections, c)
			if vars, ok := x["variable"].([]any); ok && len(vars) > 0 {
				st.Environments = append(st.Environments, apiEnv{Name: c.Name, Vars: kvVars(vars, "key", "value", "disabled")})
			}
			return st, nil
		}
		if vals, ok := x["values"].([]any); ok { // entorno de Postman
			st.Environments = append(st.Environments, apiEnv{Name: apiStr(x["name"]), Vars: kvVars(vals, "key", "value", "enabled")})
			return st, nil
		}
		if reqs, ok := x["requests"].([]any); ok { // colección exportada de Thunder Client
			name := apiStr(x["collectionName"])
			if name == "" {
				name = apiStr(x["colName"])
			}
			c := apiCollection{Name: name}
			for _, r := range reqs {
				if m, ok := r.(map[string]any); ok {
					c.Requests = append(c.Requests, thunderReq(m))
				}
			}
			st.Collections = append(st.Collections, c)
			return st, nil
		}
		if _, ok := x["envName"]; ok { // entorno de Thunder Client
			st.Environments = append(st.Environments, apiEnv{Name: apiStr(x["envName"]), Vars: kvVars(anyList(x["data"]), "name", "value", "")})
			return st, nil
		}
	case []any: // thunderclient.json (peticiones con colId) o thunderCollection.json
		byCol := map[string]*apiCollection{}
		var order []string
		for _, it := range x {
			m, _ := it.(map[string]any)
			if m == nil {
				continue
			}
			if _, isReq := m["method"]; !isReq {
				continue
			}
			col := apiStr(m["colId"])
			if byCol[col] == nil {
				byCol[col] = &apiCollection{Name: "Thunder Client " + fmt.Sprint(len(order)+1)}
				order = append(order, col)
			}
			byCol[col].Requests = append(byCol[col].Requests, thunderReq(m))
		}
		for _, k := range order {
			st.Collections = append(st.Collections, *byCol[k])
		}
		if len(order) > 0 {
			return st, nil
		}
	}
	return nil, errors.New("formato no reconocido")
}

func apiStr(v any) string {
	if v == nil {
		return ""
	}
	if s, ok := v.(string); ok {
		return s
	}
	return fmt.Sprint(v)
}

func anyList(v any) []any {
	l, _ := v.([]any)
	return l
}

// kvVars: [{key, value, enabled|disabled}] → mapa (flag "" = sin bandera).
func kvVars(list []any, k, v, flag string) map[string]string {
	out := map[string]string{}
	for _, it := range list {
		m, _ := it.(map[string]any)
		if m == nil {
			continue
		}
		if flag == "disabled" && m["disabled"] == true || flag == "enabled" && m["enabled"] == false {
			continue
		}
		out[apiStr(m[k])] = apiStr(m[v])
	}
	return out
}

func kvList(list []any, k, v string, offKey string, offWhen bool) []apiKV {
	var out []apiKV
	for _, it := range list {
		m, _ := it.(map[string]any)
		if m == nil {
			continue
		}
		on := true
		if b, ok := m[offKey].(bool); ok && b == offWhen {
			on = false
		}
		out = append(out, apiKV{K: apiStr(m[k]), V: apiStr(m[v]), On: on})
	}
	return out
}

func postmanItems(items any, prefix string, c *apiCollection) {
	for _, it := range anyList(items) {
		m, _ := it.(map[string]any)
		if m == nil {
			continue
		}
		name := apiStr(m["name"])
		if sub, ok := m["item"]; ok { // carpeta
			postmanItems(sub, prefix+name+" / ", c)
			continue
		}
		rq, _ := m["request"].(map[string]any)
		if rq == nil {
			continue
		}
		r := apiReq{Name: prefix + name, Method: strings.ToUpper(apiStr(rq["method"])), BodyType: "none"}
		switch u := rq["url"].(type) {
		case string:
			r.URL = u
		case map[string]any:
			r.URL = apiStr(u["raw"])
		}
		if i := strings.IndexByte(r.URL, '?'); i >= 0 {
			for _, kv := range strings.Split(r.URL[i+1:], "&") {
				k, v, _ := strings.Cut(kv, "=")
				r.Params = append(r.Params, apiKV{K: k, V: v, On: true})
			}
			r.URL = r.URL[:i]
		}
		r.Headers = kvList(anyList(rq["header"]), "key", "value", "disabled", true)
		if b, ok := rq["body"].(map[string]any); ok {
			switch apiStr(b["mode"]) {
			case "raw":
				r.Body = apiStr(b["raw"])
				lang := ""
				if o, ok := b["options"].(map[string]any); ok {
					if rw, ok := o["raw"].(map[string]any); ok {
						lang = apiStr(rw["language"])
					}
				}
				switch lang {
				case "json":
					r.BodyType = "json"
				case "xml":
					r.BodyType = "xml"
				default:
					r.BodyType = "text"
					if t := strings.TrimSpace(r.Body); strings.HasPrefix(t, "{") || strings.HasPrefix(t, "[") {
						r.BodyType = "json"
					}
				}
			case "urlencoded":
				r.BodyType, r.Form = "form", kvList(anyList(b["urlencoded"]), "key", "value", "disabled", true)
			case "formdata":
				r.BodyType, r.Form = "multipart", kvList(anyList(b["formdata"]), "key", "value", "disabled", true)
			}
		}
		if a, ok := rq["auth"].(map[string]any); ok {
			get := func(kind, key string) string {
				for _, e := range anyList(a[kind]) {
					if m, ok := e.(map[string]any); ok && apiStr(m["key"]) == key {
						return apiStr(m["value"])
					}
				}
				return ""
			}
			switch apiStr(a["type"]) {
			case "bearer":
				r.Auth = apiAuth{Type: "bearer", Token: get("bearer", "token")}
			case "basic":
				r.Auth = apiAuth{Type: "basic", User: get("basic", "username"), Pass: get("basic", "password")}
			case "apikey":
				in := "header"
				if get("apikey", "in") == "query" {
					in = "query"
				}
				r.Auth = apiAuth{Type: "apikey", Key: get("apikey", "key"), Value: get("apikey", "value"), In: in}
			}
		}
		c.Requests = append(c.Requests, r)
	}
}

func thunderReq(m map[string]any) apiReq {
	r := apiReq{Name: apiStr(m["name"]), Method: strings.ToUpper(apiStr(m["method"])), URL: apiStr(m["url"]), BodyType: "none"}
	if i := strings.IndexByte(r.URL, '?'); i >= 0 {
		r.URL = r.URL[:i]
	}
	r.Params = kvList(anyList(m["params"]), "name", "value", "isDisabled", true)
	r.Headers = kvList(anyList(m["headers"]), "name", "value", "isDisabled", true)
	if b, ok := m["body"].(map[string]any); ok {
		switch t := apiStr(b["type"]); t {
		case "json", "xml", "text":
			r.BodyType, r.Body = t, apiStr(b["raw"])
		case "formencoded":
			r.BodyType, r.Form = "form", kvList(anyList(b["form"]), "name", "value", "isDisabled", true)
		case "formdata":
			r.BodyType, r.Form = "multipart", kvList(anyList(b["form"]), "name", "value", "isDisabled", true)
		}
	}
	if a, ok := m["auth"].(map[string]any); ok {
		switch apiStr(a["type"]) {
		case "bearer":
			r.Auth = apiAuth{Type: "bearer", Token: apiStr(a["bearer"])}
		case "basic":
			if b, ok := a["basic"].(map[string]any); ok {
				r.Auth = apiAuth{Type: "basic", User: apiStr(b["username"]), Pass: apiStr(b["password"])}
			}
		}
	}
	return r
}

// ---------- almacenamiento ----------

func (a *App) apiDir() string {
	if p := a.projectFolder(); p != "" {
		return filepath.Join(p, ".colabide", "http")
	}
	return filepath.Join(a.dataDir, "http")
}

// apiLoad: colecciones con los secretos locales ya mezclados (para enviar).
func apiLoad(dir string) (*apiStore, error) {
	st, err := apiLoadShared(dir)
	if err != nil {
		return nil, err
	}
	for name, vars := range apiLocal(dir) {
		found := false
		for i := range st.Environments {
			if st.Environments[i].Name == name {
				found = true
				if st.Environments[i].Vars == nil {
					st.Environments[i].Vars = map[string]string{}
				}
				for k, v := range vars {
					st.Environments[i].Vars[k] = v
				}
			}
		}
		if !found {
			st.Environments = append(st.Environments, apiEnv{Name: name, Vars: vars})
		}
	}
	return st, nil
}

// apiLocal: secretos de este equipo, por entorno.
func apiLocal(dir string) map[string]map[string]string {
	local := map[string]map[string]string{}
	if lb, err := os.ReadFile(filepath.Join(dir, "env.local.json")); err == nil {
		_ = json.Unmarshal(lb, &local)
	}
	return local
}

// apiLoadShared: sólo lo compartido (colecciones.json), sin secretos.
func apiLoadShared(dir string) (*apiStore, error) {
	st := &apiStore{}
	b, err := os.ReadFile(filepath.Join(dir, "colecciones.json"))
	if err != nil && !errors.Is(err, os.ErrNotExist) {
		return nil, err
	}
	if len(b) > 0 {
		if err := json.Unmarshal(b, st); err != nil {
			return nil, fmt.Errorf("colecciones.json: %v", err)
		}
	}
	st.Local = nil
	if st.Collections == nil {
		st.Collections = []apiCollection{}
	}
	if st.Environments == nil {
		st.Environments = []apiEnv{}
	}
	return st, nil
}

var apiMu sync.Mutex

func apiSave(dir string, st *apiStore) error {
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return err
	}
	// Los secretos van aparte (0600) y sólo si vienen; colecciones.json nunca los lleva.
	if st.Local != nil {
		lb, err := json.MarshalIndent(st.Local, "", "  ")
		if err != nil {
			return err
		}
		ltmp := filepath.Join(dir, ".env.local.json.tmp")
		if err := os.WriteFile(ltmp, append(lb, '\n'), 0o600); err != nil {
			return err
		}
		if err := os.Rename(ltmp, filepath.Join(dir, "env.local.json")); err != nil {
			return err
		}
	}
	apiEnsureIgnore(dir)
	shared := *st
	shared.Local = nil
	b, err := json.MarshalIndent(&shared, "", "  ")
	if err != nil {
		return err
	}
	tmp := filepath.Join(dir, ".colecciones.json.tmp")
	if err := os.WriteFile(tmp, append(b, '\n'), 0o644); err != nil {
		return err
	}
	return os.Rename(tmp, filepath.Join(dir, "colecciones.json"))
}

func (a *App) apiVars(st *apiStore, env string) map[string]string {
	if env == "" {
		env = st.Active
	}
	for _, e := range st.Environments {
		if e.Name == env {
			return e.Vars
		}
	}
	return nil
}

// apiSendLocal: envía con las variables del entorno elegido (env vacío = el activo).
func (a *App) apiSendLocal(ctx context.Context, r apiReq, env string) (*apiResp, error) {
	st, err := apiLoad(a.apiDir())
	if err != nil {
		return nil, err
	}
	return apiDo(ctx, r.resolved(a.apiVars(st, env)))
}

func (a *App) apiHistoryAdd(r apiReq, res *apiResp, errText string) {
	path := filepath.Join(a.dataDir, "http-history.json")
	apiMu.Lock()
	defer apiMu.Unlock()
	var h []map[string]any
	if b, err := os.ReadFile(path); err == nil {
		_ = json.Unmarshal(b, &h)
	}
	e := map[string]any{"at": time.Now().Format(time.RFC3339), "request": r}
	if res != nil {
		e["status"], e["time_ms"], e["size"] = res.Status, res.TimeMS, res.Size
	} else {
		e["error"] = errText
	}
	h = append([]map[string]any{e}, h...)
	if len(h) > apiMaxHistory {
		h = h[:apiMaxHistory]
	}
	b, _ := json.Marshal(h)
	_ = os.WriteFile(path, b, 0o600)
}

// ---------- IPC ----------

type apiSendArgs struct {
	ID      string `json:"id"`
	Request apiReq `json:"request"`
	Env     string `json:"env"`
}

var apiInflight = struct {
	mu sync.Mutex
	m  map[string]context.CancelFunc
}{m: map[string]context.CancelFunc{}}

func apiTrack(id string) (context.Context, func()) {
	ctx, cancel := context.WithCancel(context.Background())
	if id == "" {
		return ctx, cancel
	}
	apiInflight.mu.Lock()
	if old := apiInflight.m[id]; old != nil {
		old()
	}
	apiInflight.m[id] = cancel
	apiInflight.mu.Unlock()
	return ctx, func() {
		apiInflight.mu.Lock()
		delete(apiInflight.m, id)
		apiInflight.mu.Unlock()
		cancel()
	}
}

// apiCancelPrefix corta todas las peticiones en vuelo cuyo id empieza por prefix (las de
// un invitado: "<HUELLA>:"). Se usa al quitarle net o al expulsarlo.
func apiCancelPrefix(prefix string) int {
	apiInflight.mu.Lock()
	var cs []context.CancelFunc
	for id, c := range apiInflight.m {
		if strings.HasPrefix(id, prefix) {
			cs = append(cs, c)
		}
	}
	apiInflight.mu.Unlock()
	for _, c := range cs {
		c()
	}
	return len(cs)
}

func apiCancel(id string) {
	apiInflight.mu.Lock()
	c := apiInflight.m[id]
	apiInflight.mu.Unlock()
	if c != nil {
		c()
	}
}

func (a *App) registerAPIClient() {
	h := a.srv.Handle
	h("api.send", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[apiSendArgs](raw)
		if err != nil {
			return nil, err
		}
		var res *apiResp
		if j, ok := a.remoteRoom(); ok {
			out, err := a.askHost(j, "api.send", p)
			if err == nil {
				res = &apiResp{}
				err = json.Unmarshal(out, res)
			}
			a.apiHistoryAdd(p.Request, res, errText(err))
			return res, err
		}
		ctx, done := apiTrack(p.ID)
		defer done()
		res, err = a.apiSendLocal(ctx, p.Request, p.Env)
		a.apiHistoryAdd(p.Request, res, errText(err))
		return res, err
	})
	h("api.cancel", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct {
			ID string `json:"id"`
		}
		_ = json.Unmarshal(raw, &p)
		if j, ok := a.remoteRoom(); ok {
			_, _ = a.askHost(j, "api.cancel", p)
		}
		apiCancel(p.ID)
		return map[string]any{}, nil
	})
	h("api.load", func(_ context.Context, _ json.RawMessage) (any, error) {
		if j, ok := a.remoteRoom(); ok {
			out, err := a.askHost(j, "api.load", map[string]any{})
			return json.RawMessage(out), err
		}
		st, err := apiLoadShared(a.apiDir())
		if err == nil {
			st.Local = apiLocal(a.apiDir())
		}
		return st, err
	})
	h("api.save", func(_ context.Context, raw json.RawMessage) (any, error) {
		st, err := ipc.Decode[apiStore](raw)
		if err != nil {
			return nil, err
		}
		if j, ok := a.remoteRoom(); ok {
			st.Local = nil
			_, err := a.askHost(j, "api.save", st)
			return map[string]any{}, err
		}
		apiMu.Lock()
		defer apiMu.Unlock()
		dir := a.apiDir()
		// Sin "local" en la petición: se conservan los secretos que ya había.
		if st.Local == nil {
			st.Local = apiLocal(dir)
		}
		moved := apiProtect(&st)
		if err := apiSave(dir, &st); err != nil {
			return nil, err
		}
		return map[string]any{"moved": moved, "warning": apiGitWarning(dir)}, nil
	})
	h("api.history", func(_ context.Context, _ json.RawMessage) (any, error) {
		var hist []any
		if b, err := os.ReadFile(filepath.Join(a.dataDir, "http-history.json")); err == nil {
			_ = json.Unmarshal(b, &hist)
		}
		if hist == nil {
			hist = []any{}
		}
		return map[string]any{"history": hist}, nil
	})
	h("api.import", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct {
			Text string `json:"text"`
			Path string `json:"path"`
		}
		_ = json.Unmarshal(raw, &p)
		if p.Path != "" {
			b, err := os.ReadFile(p.Path)
			if err != nil {
				return nil, err
			}
			p.Text = string(b)
		}
		return apiImport(p.Text)
	})
	h("api.discover", func(ctx context.Context, raw json.RawMessage) (any, error) {
		var p struct {
			URL string `json:"url"`
		}
		if err := json.Unmarshal(raw, &p); err != nil {
			return nil, err
		}
		res, err := apiDiscover(ctx, p.URL)
		if err != nil {
			return nil, err
		}
		return map[string]any{"result": res, "collection": discCollection(res)}, nil
	})
	h("api.curl", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[apiSendArgs](raw)
		if err != nil {
			return nil, err
		}
		s, err := apiToCurl(p.Request)
		return map[string]any{"curl": s}, err
	})
}

func errText(err error) string {
	if err == nil {
		return ""
	}
	return err.Error()
}

// apiGuest: peticiones de un invitado (por /room/app), con sus permisos.
func (a *App) apiGuest(g session.Guest, method string, params json.RawMessage) (any, error) {
	switch method {
	case "api.send":
		if g.Perms&session.PermNet == 0 {
			return nil, errors.New("el anfitrión no te ha dado el permiso net (peticiones desde su red)")
		}
		var p apiSendArgs
		if err := json.Unmarshal(params, &p); err != nil {
			return nil, err
		}
		id := g.Fingerprint + ":" + p.ID
		ctx, done := apiTrack(id)
		defer done()
		a.audit.Record("api_send", map[string]any{"guest": g.Fingerprint, "method": p.Request.Method, "url": p.Request.URL})
		// Sólo variables compartidas: los secretos locales del anfitrión nunca se sustituyen en
		// la petición de un invitado (podría mandarlos a su propio servidor con ?t={{token}}).
		st, err := apiLoadShared(a.apiDir())
		if err != nil {
			return nil, err
		}
		return apiDo(apiGuestCtx(ctx), p.Request.resolved(a.apiVars(st, p.Env)))
	case "api.cancel":
		var p struct {
			ID string `json:"id"`
		}
		_ = json.Unmarshal(params, &p)
		apiCancel(g.Fingerprint + ":" + p.ID)
		return map[string]any{}, nil
	case "api.load":
		if g.Perms&session.PermRead == 0 {
			return nil, errors.New("sin permiso read")
		}
		// Los secretos locales del anfitrión no salen de su equipo.
		return apiLoadShared(a.apiDir())
	case "api.save":
		if g.Perms&session.PermWrite == 0 {
			return nil, errors.New("sin permiso write")
		}
		var st apiStore
		if err := json.Unmarshal(params, &st); err != nil {
			return nil, err
		}
		st.Local = nil // un invitado no toca los secretos del anfitrión
		// Un secreto escrito tal cual acabaría en el repositorio del anfitrión: se rechaza.
		if apiHasLiteral(&st) {
			return nil, errors.New("la petición lleva un secreto escrito tal cual (token, contraseña o API key): usa una {{variable}} y pide al anfitrión que guarde su valor en su entorno local")
		}
		apiMu.Lock()
		defer apiMu.Unlock()
		return map[string]any{}, apiSave(a.apiDir(), &st)
	}
	return nil, errors.New("método desconocido: " + method)
}

var _ = base64.StdEncoding

// ---------- secretos fuera de lo compartido ----------

// Cabeceras que llevan credenciales.
var apiSecretHeader = regexp.MustCompile(`(?i)^(authorization|proxy-authorization|cookie|x-api-key|api-key|apikey|x-auth-token|x-access-token)$`)

func apiLiteral(v string) bool {
	v = strings.TrimSpace(v)
	return v != "" && !strings.Contains(v, "{{")
}

// apiVarName: nombre de variable a partir de un nombre de cabecera o clave ("X-API-Key" → "x_api_key").
func apiVarName(s, def string) string {
	var b strings.Builder
	for _, r := range strings.ToLower(strings.TrimSpace(s)) {
		switch {
		case r >= 'a' && r <= 'z', r >= '0' && r <= '9':
			b.WriteRune(r)
		case b.Len() > 0 && !strings.HasSuffix(b.String(), "_"):
			b.WriteByte('_')
		}
	}
	if n := strings.Trim(b.String(), "_"); n != "" {
		return n
	}
	return def
}

// apiProtect: mueve los secretos escritos tal cual (token, contraseña, API key, cabeceras de
// credenciales) al entorno local activo y deja {{variable}} en la petición. Devuelve cuántos.
func apiProtect(st *apiStore) int {
	env := st.Active
	if env == "" {
		env = "dev"
	}
	if st.Local == nil {
		st.Local = map[string]map[string]string{}
	}
	vars := st.Local[env]
	if vars == nil {
		vars = map[string]string{}
	}
	put := func(base, val string) string {
		val = strings.TrimSpace(val)
		if v, ok := vars[base]; ok && v == val {
			return base
		}
		for k, v := range vars {
			if v == val && strings.HasPrefix(k, base+"_") {
				return k
			}
		}
		name := base
		for i := 2; ; i++ {
			if _, used := vars[name]; !used {
				break
			}
			name = fmt.Sprintf("%s_%d", base, i)
		}
		vars[name] = val
		return name
	}
	n := 0
	for ci := range st.Collections {
		for ri := range st.Collections[ci].Requests {
			r := &st.Collections[ci].Requests[ri]
			switch r.Auth.Type {
			case "bearer":
				if apiLiteral(r.Auth.Token) {
					r.Auth.Token, n = "{{"+put("token", r.Auth.Token)+"}}", n+1
				}
			case "basic":
				if apiLiteral(r.Auth.Pass) {
					r.Auth.Pass, n = "{{"+put("password", r.Auth.Pass)+"}}", n+1
				}
			case "apikey":
				if apiLiteral(r.Auth.Value) {
					r.Auth.Value, n = "{{"+put(apiVarName(r.Auth.Key, "api_key"), r.Auth.Value)+"}}", n+1
				}
			}
			for hi := range r.Headers {
				h := &r.Headers[hi]
				if !apiSecretHeader.MatchString(strings.TrimSpace(h.K)) || !apiLiteral(h.V) {
					continue
				}
				// "Authorization: Bearer xyz" → "Bearer {{token}}" (el esquema se queda).
				scheme, val, base := "", strings.TrimSpace(h.V), apiVarName(h.K, "secreto")
				if strings.EqualFold(strings.TrimSpace(h.K), "authorization") {
					base = "token"
					if sp := strings.SplitN(val, " ", 2); len(sp) == 2 {
						scheme, val = sp[0]+" ", sp[1]
					}
				}
				h.V, n = scheme+"{{"+put(base, val)+"}}", n+1
			}
		}
	}
	if n > 0 {
		st.Local[env] = vars
		if st.Active == "" {
			st.Active = env
		}
		found := false
		for _, e := range st.Environments {
			found = found || e.Name == env
		}
		if !found {
			st.Environments = append(st.Environments, apiEnv{Name: env, Vars: map[string]string{}})
		}
	}
	return n
}

// apiHasLiteral: ¿hay algún secreto escrito tal cual? (sin tocar st)
func apiHasLiteral(st *apiStore) bool {
	b, _ := json.Marshal(st)
	var cp apiStore
	_ = json.Unmarshal(b, &cp)
	return apiProtect(&cp) > 0
}

// apiEnsureIgnore: .colabide/http/.gitignore con env.local.json (y los temporales), sin
// tocar el .gitignore del proyecto ni quitar lo que ya hubiera.
func apiEnsureIgnore(dir string) {
	path := filepath.Join(dir, ".gitignore")
	b, _ := os.ReadFile(path)
	have := map[string]bool{}
	for _, l := range strings.Split(string(b), "\n") {
		have[strings.TrimSpace(l)] = true
	}
	var add []string
	for _, want := range []string{"env.local.json", ".*.tmp"} {
		if !have[want] {
			add = append(add, want)
		}
	}
	if len(add) == 0 {
		return
	}
	text := string(b)
	if text == "" {
		text = "# ColabIDE: secretos de este equipo, nunca a Git\n"
	} else if !strings.HasSuffix(text, "\n") {
		text += "\n"
	}
	_ = os.WriteFile(path, []byte(text+strings.Join(add, "\n")+"\n"), 0o644)
}

// apiGitWarning: aviso si env.local.json ya está en Git (el .gitignore no lo saca de ahí).
func apiGitWarning(dir string) string {
	if _, err := os.Stat(filepath.Join(dir, "env.local.json")); err != nil {
		return ""
	}
	cmd := exec.Command("git", "-C", dir, "ls-files", "--error-unmatch", "env.local.json")
	if cmd.Run() == nil {
		return "env.local.json ya está en Git: sácalo con «git rm --cached .colabide/http/env.local.json» y cambia esos secretos (siguen en el historial)"
	}
	return ""
}
