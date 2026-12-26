package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"regexp"
	"sort"
	"strings"
	"sync"
	"time"

	yaml "go.yaml.in/yaml/v4"
)

// Descubrir la API de una URL: primero su descripción publicada (OpenAPI/Swagger, catálogo
// /.well-known/api-catalog, GraphQL, WordPress); si no hay, qué APIs expone (raíces /api, /v1…,
// enlaces de la raíz, robots.txt, métodos de OPTIONS). Nunca adivina rutas sueltas.

type discEndpoint struct {
	Method  string `json:"method"`
	Path    string `json:"path"`
	URL     string `json:"url"`
	Summary string `json:"summary,omitempty"`
	Tag     string `json:"tag,omitempty"`
}

type discAPI struct {
	URL    string `json:"url"`
	Kind   string `json:"kind"`
	Status int    `json:"status"`
	Note   string `json:"note,omitempty"`
}

type discResult struct {
	Base      string         `json:"base"`
	Source    string         `json:"source"` // openapi | swagger | graphql | wordpress | apis | none
	SourceURL string         `json:"source_url,omitempty"`
	Title     string         `json:"title,omitempty"`
	Endpoints []discEndpoint `json:"endpoints"`
	APIs      []discAPI      `json:"apis"`
	Tried     int            `json:"tried"`
	Note      string         `json:"note,omitempty"`
}

const discMaxBody = 8 << 20

var discClient = &http.Client{
	Timeout: 8 * time.Second,
	CheckRedirect: func(req *http.Request, via []*http.Request) error {
		if len(via) >= 4 {
			return errors.New("demasiadas redirecciones")
		}
		return nil
	},
}

type discHit struct {
	status int
	ctype  string
	body   []byte
	allow  string
	final  string
}

func discFetch(ctx context.Context, method, u string, body []byte, headers map[string]string) (*discHit, error) {
	var rd io.Reader
	if body != nil {
		rd = bytes.NewReader(body)
	}
	req, err := http.NewRequestWithContext(ctx, method, u, rd)
	if err != nil {
		return nil, err
	}
	req.Header.Set("User-Agent", "ColabIDE-API-Client")
	req.Header.Set("Accept", "application/json, application/yaml, text/yaml, application/vnd.oai.openapi+json, */*;q=0.5")
	for k, v := range headers {
		req.Header.Set(k, v)
	}
	res, err := discClient.Do(req)
	if err != nil {
		return nil, err
	}
	defer res.Body.Close()
	b, _ := io.ReadAll(io.LimitReader(res.Body, discMaxBody))
	return &discHit{status: res.StatusCode, ctype: res.Header.Get("Content-Type"), body: b, allow: res.Header.Get("Allow"), final: res.Request.URL.String()}, nil
}

// discDecode: JSON o YAML a un mapa.
func discDecode(b []byte) map[string]any {
	b = bytes.TrimSpace(b)
	if len(b) == 0 {
		return nil
	}
	var m map[string]any
	if b[0] == '{' {
		if json.Unmarshal(b, &m) == nil {
			return m
		}
		return nil
	}
	if b[0] == '<' {
		return nil
	}
	var y any
	if yaml.Unmarshal(b, &y) != nil {
		return nil
	}
	if mm, ok := discNormalize(y).(map[string]any); ok {
		return mm
	}
	return nil
}

func discNormalize(v any) any {
	switch t := v.(type) {
	case map[string]any:
		for k, x := range t {
			t[k] = discNormalize(x)
		}
		return t
	case map[any]any:
		m := map[string]any{}
		for k, x := range t {
			m[fmt.Sprint(k)] = discNormalize(x)
		}
		return m
	case []any:
		for i := range t {
			t[i] = discNormalize(t[i])
		}
	}
	return v
}

var rePathParam = regexp.MustCompile(`\{([A-Za-z0-9_.-]+)\}`)

var discMethods = []string{"get", "post", "put", "patch", "delete", "head", "options", "trace"}

// discSpec: endpoints de un documento OpenAPI 3 o Swagger 2.
func discSpec(doc map[string]any, specURL string) (kind, title, base string, eps []discEndpoint, ok bool) {
	paths, _ := doc["paths"].(map[string]any)
	if paths == nil {
		return
	}
	if v, _ := doc["openapi"].(string); v != "" {
		kind = "openapi"
	} else if v, _ := doc["swagger"].(string); v != "" {
		kind = "swagger"
	} else {
		return
	}
	if info, _ := doc["info"].(map[string]any); info != nil {
		title, _ = info["title"].(string)
		if v, _ := info["version"].(string); v != "" {
			title += " " + v
		}
	}
	su, _ := url.Parse(specURL)
	if kind == "openapi" {
		if servers, _ := doc["servers"].([]any); len(servers) > 0 {
			if s0, _ := servers[0].(map[string]any); s0 != nil {
				base, _ = s0["url"].(string)
			}
		}
	} else {
		host, _ := doc["host"].(string)
		bp, _ := doc["basePath"].(string)
		scheme := su.Scheme
		if sc, _ := doc["schemes"].([]any); len(sc) > 0 {
			if s, _ := sc[0].(string); s != "" {
				scheme = s
			}
		}
		if host == "" {
			host = su.Host
		}
		base = scheme + "://" + host + bp
	}
	if b, err := su.Parse(base); err == nil && base != "" {
		base = b.String()
	} else if base == "" {
		base = su.Scheme + "://" + su.Host
	}
	base = strings.TrimSuffix(base, "/")
	keys := make([]string, 0, len(paths))
	for k := range paths {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	for _, p := range keys {
		ops, _ := paths[p].(map[string]any)
		for _, m := range discMethods {
			op, ok := ops[m].(map[string]any)
			if !ok {
				continue
			}
			// {id} → {{id}}: así lo rellenan las variables del cliente.
			e := discEndpoint{Method: strings.ToUpper(m), Path: p, URL: base + rePathParam.ReplaceAllString(p, "{{$1}}")}
			e.Summary, _ = op["summary"].(string)
			if e.Summary == "" {
				e.Summary, _ = op["operationId"].(string)
			}
			if tags, _ := op["tags"].([]any); len(tags) > 0 {
				e.Tag, _ = tags[0].(string)
			}
			eps = append(eps, e)
		}
	}
	return kind, title, base, eps, true
}

var discSpecPaths = []string{
	"/openapi.json", "/openapi.yaml", "/openapi.yml", "/openapi",
	"/swagger.json", "/swagger.yaml", "/swagger/v1/swagger.json", "/swagger/doc.json",
	"/v3/api-docs", "/v2/api-docs", "/api-docs", "/api-docs.json", "/api/openapi.json", "/api/swagger.json",
	"/api/v1/openapi.json", "/api/docs/openapi.json", "/docs/openapi.json", "/openapi/v1.json",
	"/.well-known/openapi.json", "/.well-known/openapi.yaml",
}

var discUIPaths = []string{"/docs", "/swagger-ui.html", "/swagger-ui/index.html", "/swagger", "/api/docs", "/redoc", "/v3/api-docs/swagger-config"}

var discRoots = []string{"/api", "/api/v1", "/api/v2", "/v1", "/v2", "/rest", "/rest/v1", "/graphql", "/api/graphql", "/wp-json", "/.well-known/api-catalog", "/odata", "/jsonapi", "/api/v3"}

var reSpecURL = regexp.MustCompile(`(?:url|configUrl|spec-url)\s*[:=]\s*["']([^"']+\.(?:json|ya?ml)[^"']*|[^"']*api-docs[^"']*)["']`)

func apiDiscover(ctx context.Context, raw string) (*discResult, error) {
	raw = strings.TrimSpace(raw)
	if raw == "" {
		return nil, errors.New("escribe una URL")
	}
	if !strings.Contains(raw, "://") {
		raw = "https://" + raw
	}
	u, err := url.Parse(raw)
	if err != nil || u.Host == "" || (u.Scheme != "http" && u.Scheme != "https") {
		return nil, errors.New("URL no válida (http:// o https://)")
	}
	ctx, cancel := context.WithTimeout(ctx, 40*time.Second)
	defer cancel()
	origin := u.Scheme + "://" + u.Host
	prefix := strings.TrimSuffix(u.Path, "/")
	res := &discResult{Base: origin + prefix, Source: "none", Endpoints: []discEndpoint{}, APIs: []discAPI{}}
	var mu sync.Mutex
	count := func() { mu.Lock(); res.Tried++; mu.Unlock() }

	// 1) La propia URL y las rutas habituales de la descripción (en paralelo, 6 a la vez).
	cands := []string{raw}
	seen := map[string]bool{raw: true}
	add := func(s string) {
		if !seen[s] {
			seen[s] = true
			cands = append(cands, s)
		}
	}
	for _, p := range discSpecPaths {
		if prefix != "" {
			add(origin + prefix + p)
		}
		add(origin + p)
	}
	type found struct {
		url string
		doc map[string]any
	}
	var hits []found
	sem := make(chan struct{}, 6)
	var wg sync.WaitGroup
	for i, c := range cands {
		wg.Add(1)
		go func(i int, c string) {
			defer wg.Done()
			sem <- struct{}{}
			defer func() { <-sem }()
			count()
			h, err := discFetch(ctx, "GET", c, nil, nil)
			if err != nil || h.status != 200 {
				return
			}
			if doc := discDecode(h.body); doc != nil {
				if _, ok := doc["paths"]; ok {
					mu.Lock()
					hits = append(hits, found{c, doc})
					mu.Unlock()
				}
			}
		}(i, c)
	}
	wg.Wait()
	// Páginas de Swagger UI / ReDoc: la URL de la descripción va dentro.
	if len(hits) == 0 {
		for _, p := range discUIPaths {
			count()
			h, err := discFetch(ctx, "GET", origin+p, nil, nil)
			if err != nil || h.status != 200 {
				continue
			}
			var specs []string
			if doc := discDecode(h.body); doc != nil { // swagger-config
				if us, _ := doc["urls"].([]any); len(us) > 0 {
					for _, x := range us {
						if m, _ := x.(map[string]any); m != nil {
							if s, _ := m["url"].(string); s != "" {
								specs = append(specs, s)
							}
						}
					}
				} else if s, _ := doc["url"].(string); s != "" {
					specs = append(specs, s)
				}
			}
			for _, m := range reSpecURL.FindAllSubmatch(h.body, 5) {
				specs = append(specs, string(m[1]))
			}
			base, _ := url.Parse(h.final)
			for _, s := range specs {
				su, err := base.Parse(s)
				if err != nil {
					continue
				}
				count()
				sh, err := discFetch(ctx, "GET", su.String(), nil, nil)
				if err == nil && sh.status == 200 {
					if doc := discDecode(sh.body); doc != nil {
						if _, ok := doc["paths"]; ok {
							hits = append(hits, found{su.String(), doc})
						}
					}
				}
			}
			if len(hits) > 0 {
				break
			}
		}
	}
	if len(hits) > 0 {
		// La más completa (si hay varias versiones).
		best := -1
		for i, f := range hits {
			if best < 0 || len(f.doc["paths"].(map[string]any)) > len(hits[best].doc["paths"].(map[string]any)) {
				best = i
			}
		}
		kind, title, base, eps, ok := discSpec(hits[best].doc, hits[best].url)
		if ok {
			res.Source, res.SourceURL, res.Title, res.Base, res.Endpoints = kind, hits[best].url, title, base, eps
			return res, nil
		}
	}

	// 2) GraphQL: introspección (sólo nombres de consultas y mutaciones).
	gq := []string{}
	if strings.Contains(strings.ToLower(u.Path), "graphql") {
		gq = append(gq, raw)
	}
	gq = append(gq, origin+"/graphql", origin+"/api/graphql")
	q := []byte(`{"query":"{ __schema { queryType { fields { name description } } mutationType { fields { name description } } } }"}`)
	for _, g := range gq {
		count()
		h, err := discFetch(ctx, "POST", g, q, map[string]string{"Content-Type": "application/json"})
		if err != nil || h.status != 200 {
			continue
		}
		var out struct {
			Data struct {
				Schema struct {
					QueryType *struct {
						Fields []struct{ Name, Description string }
					} `json:"queryType"`
					MutationType *struct {
						Fields []struct{ Name, Description string }
					} `json:"mutationType"`
				} `json:"__schema"`
			} `json:"data"`
		}
		if json.Unmarshal(h.body, &out) != nil || out.Data.Schema.QueryType == nil {
			continue
		}
		for _, f := range out.Data.Schema.QueryType.Fields {
			res.Endpoints = append(res.Endpoints, discEndpoint{Method: "QUERY", Path: f.Name, URL: g, Summary: f.Description, Tag: "GraphQL"})
		}
		if mt := out.Data.Schema.MutationType; mt != nil {
			for _, f := range mt.Fields {
				res.Endpoints = append(res.Endpoints, discEndpoint{Method: "MUTATION", Path: f.Name, URL: g, Summary: f.Description, Tag: "GraphQL"})
			}
		}
		res.Source, res.SourceURL, res.Base = "graphql", g, g
		return res, nil
	}

	// 3) WordPress: /wp-json lista sus rutas.
	count()
	if h, err := discFetch(ctx, "GET", origin+"/wp-json", nil, nil); err == nil && h.status == 200 {
		var wp struct {
			Name   string                                `json:"name"`
			Routes map[string]struct{ Methods []string } `json:"routes"`
		}
		if json.Unmarshal(h.body, &wp) == nil && len(wp.Routes) > 0 {
			keys := make([]string, 0, len(wp.Routes))
			for k := range wp.Routes {
				keys = append(keys, k)
			}
			sort.Strings(keys)
			for _, k := range keys {
				for _, m := range wp.Routes[k].Methods {
					res.Endpoints = append(res.Endpoints, discEndpoint{Method: m, Path: k, URL: origin + "/wp-json" + k})
				}
			}
			res.Source, res.SourceURL, res.Title, res.Base = "wordpress", origin+"/wp-json", wp.Name, origin+"/wp-json"
			return res, nil
		}
	}

	// 4) No publica su descripción: qué APIs expone.
	res.Source = "apis"
	// Línea base: muchos servidores contestan igual a cualquier ruta (401 de una pasarela, la
	// página de una SPA, un JSON de «no encontrado» con 200). Lo que conteste como una ruta
	// inventada no es una API.
	type sig struct {
		status int
		ctype  string
		size   int
	}
	var base []sig
	for _, fake := range []string{"/colabide-no-existe-7f3a", "/api/colabide-no-existe-7f3a"} {
		count()
		if h, err := discFetch(ctx, "GET", origin+fake, nil, nil); err == nil {
			base = append(base, sig{h.status, strings.Split(h.ctype, ";")[0], len(h.body)})
		}
	}
	sameAsFake := func(h *discHit) bool {
		ct := strings.Split(h.ctype, ";")[0]
		for _, b := range base {
			if b.status == h.status && b.ctype == ct {
				d := b.size - len(h.body)
				if d < 0 {
					d = -d
				}
				if d <= 64 || h.status == 401 || h.status == 403 || h.status == 405 {
					return true
				}
			}
		}
		return false
	}
	probe := func(u2, kind string) {
		count()
		h, err := discFetch(ctx, "GET", u2, nil, nil)
		if err != nil || h.status == 404 || h.status == 410 || h.status >= 500 {
			return
		}
		if sameAsFake(h) {
			return
		}
		ct := strings.ToLower(h.ctype)
		api := strings.Contains(ct, "json") || strings.Contains(ct, "xml") || strings.Contains(ct, "graphql") || h.status == 401 || h.status == 403 || h.status == 405
		if !api {
			return
		}
		note := strings.TrimSpace(strings.Split(h.ctype, ";")[0])
		switch h.status {
		case 401, 403:
			note += " · pide autenticación"
		case 405:
			note += " · existe (método no permitido con GET)"
		}
		mu.Lock()
		res.APIs = append(res.APIs, discAPI{URL: u2, Kind: kind, Status: h.status, Note: note})
		mu.Unlock()
		// Enlaces de la respuesta (HAL _links, JSON:API links, índices tipo {"users": "https://…"}).
		if h.status == 200 && strings.Contains(ct, "json") {
			var m map[string]any
			if json.Unmarshal(h.body, &m) == nil {
				for _, l := range discLinks(m, h.final) {
					mu.Lock()
					res.APIs = append(res.APIs, discAPI{URL: l, Kind: "enlace", Status: 0, Note: "enlazado desde " + u2})
					mu.Unlock()
				}
			}
		}
	}
	var wg2 sync.WaitGroup
	targets := map[string]string{raw: "la URL"}
	for _, r := range discRoots {
		targets[origin+r] = "raíz"
		if prefix != "" {
			targets[origin+prefix+r] = "raíz"
		}
	}
	for t, k := range targets {
		wg2.Add(1)
		go func(t, k string) {
			defer wg2.Done()
			sem <- struct{}{}
			defer func() { <-sem }()
			probe(t, k)
		}(t, k)
	}
	wg2.Wait()
	// OPTIONS: qué métodos admite la URL.
	count()
	if h, err := discFetch(ctx, "OPTIONS", raw, nil, nil); err == nil && h.allow != "" {
		for _, m := range strings.Split(h.allow, ",") {
			m = strings.TrimSpace(m)
			if m != "" {
				res.Endpoints = append(res.Endpoints, discEndpoint{Method: strings.ToUpper(m), Path: u.Path, URL: raw, Summary: "admitido según OPTIONS"})
			}
		}
	}
	// robots.txt: rutas que mencionen api.
	count()
	if h, err := discFetch(ctx, "GET", origin+"/robots.txt", nil, nil); err == nil && h.status == 200 {
		for _, l := range strings.Split(string(h.body), "\n") {
			l = strings.TrimSpace(l)
			low := strings.ToLower(l)
			if (strings.HasPrefix(low, "allow:") || strings.HasPrefix(low, "disallow:")) && strings.Contains(low, "api") {
				p := strings.TrimSpace(l[strings.Index(l, ":")+1:])
				res.APIs = append(res.APIs, discAPI{URL: origin + p, Kind: "robots.txt", Note: l})
			}
		}
	}
	sort.Slice(res.APIs, func(i, j int) bool { return res.APIs[i].URL < res.APIs[j].URL })
	res.APIs = discDedup(res.APIs)
	if len(res.APIs) == 0 && len(res.Endpoints) == 0 {
		res.Source = "none"
		res.Note = "No publica descripción (OpenAPI/Swagger, GraphQL, WordPress) ni responde en las raíces habituales de API. Sin documentación no hay forma fiable de listar sus rutas."
	} else {
		res.Note = "No publica descripción de su API: esto es lo que responde como API. Abre cada una para ver qué devuelve."
	}
	return res, nil
}

func discDedup(a []discAPI) []discAPI {
	seen := map[string]bool{}
	out := a[:0]
	for _, x := range a {
		if !seen[x.URL] {
			seen[x.URL] = true
			out = append(out, x)
		}
	}
	return out
}

// discLinks: URLs del mismo sitio que aparecen como enlaces en la raíz de una respuesta JSON.
func discLinks(m map[string]any, from string) []string {
	base, err := url.Parse(from)
	if err != nil {
		return nil
	}
	var out []string
	addURL := func(s string) {
		if len(out) >= 50 {
			return
		}
		u, err := base.Parse(s)
		if err != nil || u.Host != base.Host || (u.Scheme != "http" && u.Scheme != "https") {
			return
		}
		out = append(out, u.String())
	}
	var visitLinks func(v any)
	visitLinks = func(v any) {
		switch t := v.(type) {
		case string:
			if strings.HasPrefix(t, "/") || strings.HasPrefix(t, "http") {
				addURL(t)
			}
		case map[string]any:
			if h, ok := t["href"].(string); ok {
				addURL(h)
			}
			for _, x := range t {
				visitLinks(x)
			}
		case []any:
			for _, x := range t {
				visitLinks(x)
			}
		}
	}
	for _, k := range []string{"_links", "links", "resources", "endpoints", "apis"} {
		if v, ok := m[k]; ok {
			visitLinks(v)
		}
	}
	// Índice plano: {"users_url": "https://api…/users", …} (como la raíz de GitHub).
	for _, v := range m {
		if s, ok := v.(string); ok && strings.HasPrefix(s, "http") {
			addURL(strings.SplitN(s, "{", 2)[0])
		}
	}
	return out
}

// discCollection: lo descubierto como colección del cliente.
func discCollection(r *discResult) map[string]any {
	name := r.Title
	if name == "" {
		if u, err := url.Parse(r.Base); err == nil {
			name = u.Host
		}
	}
	var reqs []apiReq
	for _, e := range r.Endpoints {
		m := e.Method
		body := ""
		bt := ""
		switch m {
		case "QUERY", "MUTATION":
			kw := "query"
			if m == "MUTATION" {
				kw = "mutation"
			}
			body = fmt.Sprintf(`{"query": "%s { %s }"}`, kw, e.Path)
			bt, m = "json", "POST"
		}
		n := e.Summary
		if n == "" || len(n) > 60 {
			n = e.Method + " " + e.Path
		}
		reqs = append(reqs, apiReq{Name: n, Method: m, URL: e.URL, BodyType: bt, Body: body})
	}
	if len(reqs) == 0 {
		for _, a := range r.APIs {
			n := a.URL
			if u, err := url.Parse(a.URL); err == nil && u.Path != "" {
				n = u.Path
			}
			reqs = append(reqs, apiReq{Name: n, Method: "GET", URL: a.URL})
		}
	}
	return map[string]any{"name": name, "requests": reqs}
}
