package main

import (
	"context"
	"encoding/json"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestApiCurl(t *testing.T) {
	r, err := apiFromCurl(`curl -X POST 'https://api.x.com/v1/items?page=2&q=a%20b' \
  -H 'Authorization: Bearer abc' -H "X-Trace: 1" \
  --data-raw '{"name":"pe\'dro"}'`)
	if err == nil {
		t.Fatal("comillas mal cerradas debían fallar")
	}
	r, err = apiFromCurl("curl -X POST 'https://api.x.com/v1/items?page=2&q=a%20b' \\\n  -H 'Authorization: Bearer abc' -H \"X-Trace: 1\" \\\n  --data-raw '{\"name\":\"x\"}'")
	if err != nil {
		t.Fatal(err)
	}
	if r.Method != "POST" || r.URL != "https://api.x.com/v1/items" || r.Auth.Token != "abc" || r.BodyType != "json" || r.Body != `{"name":"x"}` {
		t.Fatalf("%+v", r)
	}
	if len(r.Params) != 2 || r.Params[1].V != "a b" || len(r.Headers) != 1 || r.Headers[0].K != "X-Trace" {
		t.Fatalf("params/headers %+v %+v", r.Params, r.Headers)
	}
	r, _ = apiFromCurl("curl -u ana:secreto -d a=1 -d b=2 localhost:8080/login")
	if r.Method != "POST" || r.BodyType != "form" || len(r.Form) != 2 || r.Auth.User != "ana" {
		t.Fatalf("form %+v", r)
	}
	r, _ = apiFromCurl("curl -G --data q=x http://h/s")
	if r.Method != "GET" || len(r.Params) != 1 {
		t.Fatalf("-G %+v", r)
	}
	// ida y vuelta
	s, err := apiToCurl(apiReq{Method: "PUT", URL: "http://h/a", BodyType: "json", Body: `{"a":"it's"}`, Headers: []apiKV{{K: "X", V: "1", On: true}}})
	if err != nil {
		t.Fatal(err)
	}
	back, err := apiFromCurl(s)
	if err != nil || back.Method != "PUT" || back.Body != `{"a":"it's"}` || back.BodyType != "json" {
		t.Fatalf("%s → %+v %v", s, back, err)
	}
}

func TestApiImport(t *testing.T) {
	pm := `{"info":{"name":"Tienda","schema":"https://schema.getpostman.com/json/collection/v2.1.0/collection.json"},
	"item":[{"name":"Productos","item":[{"name":"Listar","request":{"method":"GET","url":{"raw":"{{base}}/p?limit=5"},
	"header":[{"key":"Accept","value":"application/json"},{"key":"X-Off","value":"1","disabled":true}],
	"auth":{"type":"bearer","bearer":[{"key":"token","value":"{{tok}}"}]}}}]},
	{"name":"Crear","request":{"method":"POST","url":"{{base}}/p","body":{"mode":"raw","raw":"{\"a\":1}","options":{"raw":{"language":"json"}}}}}],
	"variable":[{"key":"base","value":"http://localhost"}]}`
	st, err := apiImport(pm)
	if err != nil {
		t.Fatal(err)
	}
	c := st.Collections[0]
	if c.Name != "Tienda" || len(c.Requests) != 2 || c.Requests[0].Name != "Productos / Listar" || c.Requests[0].Auth.Token != "{{tok}}" {
		t.Fatalf("%+v", c)
	}
	if c.Requests[0].Headers[1].On || c.Requests[0].Params[0].K != "limit" || c.Requests[1].BodyType != "json" {
		t.Fatalf("%+v", c.Requests)
	}
	if st.Environments[0].Vars["base"] != "http://localhost" {
		t.Fatal("variables")
	}
	th := `[{"_id":"1","colId":"c1","name":"Ping","url":"http://h/ping","method":"GET","headers":[{"name":"A","value":"b"}]},
	{"_id":"2","colId":"c1","name":"Alta","url":"http://h/u","method":"POST","body":{"type":"formencoded","form":[{"name":"x","value":"1"}]}}]`
	st, err = apiImport(th)
	if err != nil || len(st.Collections) != 1 || len(st.Collections[0].Requests) != 2 || st.Collections[0].Requests[1].BodyType != "form" {
		t.Fatalf("%+v %v", st, err)
	}
	if _, err := apiImport("hola"); err == nil {
		t.Fatal("debía fallar")
	}
}

func TestApiSend(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/json":
			b, _ := io.ReadAll(r.Body)
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"auth":"` + r.Header.Get("Authorization") + `","q":"` + r.URL.Query().Get("q") + `","body":` + string(b) + `}`))
		case "/big":
			_, _ = w.Write([]byte(strings.Repeat("a", apiMaxBody+1000)))
		case "/bin":
			_, _ = w.Write([]byte{0xff, 0xfe, 0x00})
		case "/redir":
			http.Redirect(w, r, "/json", http.StatusFound)
		}
	}))
	defer srv.Close()
	vars := map[string]string{"base": srv.URL, "tok": "T1"}
	r := apiReq{Method: "POST", URL: "{{base}}/json", Params: []apiKV{{K: "q", V: "hola", On: true}, {K: "off", V: "1"}},
		BodyType: "json", Body: `{"x":1}`, Auth: apiAuth{Type: "bearer", Token: "{{tok}}"}}
	res, err := apiDo(context.Background(), r.resolved(vars))
	if err != nil {
		t.Fatal(err)
	}
	if res.Status != 200 || !strings.Contains(res.Body, "\"auth\": \"Bearer T1\"") || !strings.Contains(res.Body, "\"q\": \"hola\"") || !strings.Contains(res.Body, "\n  ") {
		t.Fatalf("%+v", res)
	}
	res, _ = apiDo(context.Background(), apiReq{Method: "GET", URL: srv.URL + "/big"})
	if !res.Truncated || res.Size != apiMaxBody+1000 || len(res.Body) != apiMaxBody {
		t.Fatalf("grande: %v %d", res.Truncated, res.Size)
	}
	res, _ = apiDo(context.Background(), apiReq{Method: "GET", URL: srv.URL + "/bin"})
	if !res.Binary || res.Body != "" {
		t.Fatal("binario")
	}
	res, _ = apiDo(context.Background(), apiReq{Method: "GET", URL: srv.URL + "/redir"})
	if res.Status != 200 || !strings.HasSuffix(res.FinalURL, "/json") {
		t.Fatal("redirección")
	}
	if _, err := apiDo(context.Background(), apiReq{URL: "file:///etc/passwd"}); err == nil {
		t.Fatal("file:// debía rechazarse")
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := apiDo(ctx, apiReq{URL: srv.URL + "/json"}); err == nil {
		t.Fatal("cancelada")
	}
}

func TestApiStore(t *testing.T) {
	dir := t.TempDir()
	st := &apiStore{Collections: []apiCollection{{Name: "A", Requests: []apiReq{{Method: "GET", URL: "http://x"}}}},
		Environments: []apiEnv{{Name: "dev", Vars: map[string]string{"base": "http://x"}}}, Active: "dev"}
	if err := apiSave(dir, st); err != nil {
		t.Fatal(err)
	}
	_ = os.WriteFile(dir+"/env.local.json", []byte(`{"dev":{"tok":"secreto"},"prod":{"tok":"p"}}`), 0o600)
	got, err := apiLoad(dir)
	if err != nil || got.Environments[0].Vars["tok"] != "secreto" || got.Environments[0].Vars["base"] != "http://x" || len(got.Environments) != 2 {
		t.Fatalf("%+v %v", got, err)
	}
	// Guardar con secretos: van a env.local.json (0600), nunca a colecciones.json.
	got.Local = map[string]map[string]string{"dev": {"tok": "otro"}}
	got.Environments = st.Environments
	if err := apiSave(dir, got); err != nil {
		t.Fatal(err)
	}
	shared, _ := os.ReadFile(dir + "/colecciones.json")
	if strings.Contains(string(shared), "otro") || strings.Contains(string(shared), "secreto") || strings.Contains(string(shared), "local") {
		t.Fatalf("secreto en lo compartido: %s", shared)
	}
	if fi, err := os.Stat(dir + "/env.local.json"); err != nil || fi.Mode().Perm() != 0o600 {
		t.Fatalf("env.local.json: %v %v", fi, err)
	}
	if sh, _ := apiLoadShared(dir); sh.Local != nil || sh.Environments[0].Vars["tok"] != "" {
		t.Fatalf("compartido con secretos: %+v", sh)
	}
}

func TestApiProtect(t *testing.T) {
	dir := t.TempDir()
	st := &apiStore{Collections: []apiCollection{{Name: "A", Requests: []apiReq{
		{Method: "GET", URL: "http://x", Auth: apiAuth{Type: "bearer", Token: "abc123"}},
		{Method: "GET", URL: "http://y", Auth: apiAuth{Type: "bearer", Token: "abc123"}},
		{Method: "GET", URL: "http://z", Auth: apiAuth{Type: "bearer", Token: "otro"}},
		{Method: "GET", URL: "http://w", Auth: apiAuth{Type: "apikey", Key: "X-API-Key", Value: "k1"},
			Headers: []apiKV{{K: "Authorization", V: "Basic dXNlcg==", On: true}, {K: "Accept", V: "json", On: true}}},
		{Method: "GET", URL: "http://v", Auth: apiAuth{Type: "bearer", Token: "{{token}}"}},
	}}}}
	if !apiHasLiteral(st) || st.Collections[0].Requests[0].Auth.Token != "abc123" {
		t.Fatal("apiHasLiteral no debe tocar")
	}
	if n := apiProtect(st); n != 5 {
		t.Fatalf("movidos %d", n)
	}
	r := st.Collections[0].Requests
	if r[0].Auth.Token != "{{token}}" || r[1].Auth.Token != "{{token}}" || r[2].Auth.Token != "{{token_2}}" || r[3].Auth.Value != "{{x_api_key}}" ||
		r[3].Headers[0].V != "Basic {{token_3}}" || r[3].Headers[1].V != "json" || r[4].Auth.Token != "{{token}}" {
		t.Fatalf("%+v", r)
	}
	l := st.Local["dev"]
	if st.Active != "dev" || l["token"] != "abc123" || l["token_2"] != "otro" || l["x_api_key"] != "k1" || l["token_3"] != "dUNlcg==" && l["token_3"] != "dXNlcg==" {
		t.Fatalf("local %+v activo %q", st.Local, st.Active)
	}
	if apiHasLiteral(st) {
		t.Fatal("quedan secretos")
	}
	if err := apiSave(dir, st); err != nil {
		t.Fatal(err)
	}
	shared, _ := os.ReadFile(dir + "/colecciones.json")
	if strings.Contains(string(shared), "abc123") || strings.Contains(string(shared), "k1\"") {
		t.Fatalf("secreto en lo compartido: %s", shared)
	}
	gi, _ := os.ReadFile(dir + "/.gitignore")
	if !strings.Contains(string(gi), "env.local.json") {
		t.Fatalf(".gitignore: %q", gi)
	}
	// Repetir no duplica líneas; lo que el usuario tuviera se queda.
	_ = os.WriteFile(dir+"/.gitignore", []byte("mio.txt\nenv.local.json"), 0o644)
	_ = apiSave(dir, st)
	gi, _ = os.ReadFile(dir + "/.gitignore")
	if string(gi) != "mio.txt\nenv.local.json\n.*.tmp\n" {
		t.Fatalf(".gitignore: %q", gi)
	}
	// En un repo de Git: ignorado; y si ya estaba versionado, aviso.
	if _, err := exec.LookPath("git"); err == nil {
		repo := t.TempDir()
		hd := filepath.Join(repo, ".colabide", "http")
		git := func(args ...string) {
			c := exec.Command("git", append([]string{"-C", repo}, args...)...)
			c.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null", "GIT_AUTHOR_NAME=t", "GIT_AUTHOR_EMAIL=t@t", "GIT_COMMITTER_NAME=t", "GIT_COMMITTER_EMAIL=t@t")
			if out, err := c.CombinedOutput(); err != nil {
				t.Fatalf("git %v: %v %s", args, err, out)
			}
		}
		git("init", "-q")
		if err := apiSave(hd, st); err != nil {
			t.Fatal(err)
		}
		if out, err := exec.Command("git", "-C", repo, "check-ignore", ".colabide/http/env.local.json").Output(); err != nil || !strings.Contains(string(out), "env.local.json") {
			t.Fatalf("no ignorado: %v %s", err, out)
		}
		if w := apiGitWarning(hd); w != "" {
			t.Fatalf("aviso de más: %s", w)
		}
		git("add", "-f", ".colabide/http/env.local.json")
		if w := apiGitWarning(hd); !strings.Contains(w, "git rm --cached") {
			t.Fatalf("sin aviso: %q", w)
		}
	}
}

// Un invitado no alcanza la máquina ni la red interna del anfitrión, ni siquiera por
// redirección; el anfitrión sí.
func TestApiGuestBloqueaLoopback(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/redir" {
			http.Redirect(w, r, "http://127.0.0.1:1/", http.StatusFound)
			return
		}
		io.WriteString(w, "secreto-local")
	}))
	defer srv.Close()
	if _, err := apiDo(apiGuestCtx(context.Background()), apiReq{Method: "GET", URL: srv.URL}); err == nil {
		t.Fatal("un invitado llegó a 127.0.0.1")
	}
	r, err := apiDo(context.Background(), apiReq{Method: "GET", URL: srv.URL})
	if err != nil || !strings.Contains(r.Body, "secreto-local") {
		t.Fatalf("el anfitrión debía poder: %v", err)
	}
	for _, ip := range []string{"127.0.0.1", "10.1.2.3", "192.168.1.1", "172.20.0.1", "100.100.100.200", "169.254.169.254", "::1", "fd00::1", "fe80::1", "::ffff:127.0.0.1", "64:ff9b::7f00:1", "0.0.0.0"} {
		if !apiGuestBlocked(net.ParseIP(ip)) {
			t.Errorf("%s debía estar bloqueada", ip)
		}
	}
	for _, ip := range []string{"8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"} {
		if apiGuestBlocked(net.ParseIP(ip)) {
			t.Errorf("%s no debía estar bloqueada", ip)
		}
	}
}

func TestLogOcultaSecretos(t *testing.T) {
	in := []byte(`{"kind":"x","call_key":"AAA","headers":{"Authorization":"Bearer zz"},"term_key":"k1","alias":"ana","password":"p"}`)
	out := logRedact(in)
	for _, s := range []string{"AAA", "Bearer zz", "k1", `"p"`} {
		if strings.Contains(out, s) {
			t.Fatalf("se coló %q en el registro: %s", s, out)
		}
	}
	if !strings.Contains(out, "ana") {
		t.Fatal("se ocultó de más")
	}
}

func TestSalaNoCompartePersonal(t *testing.T) {
	home, _ := os.UserHomeDir()
	for _, bad := range []string{"/", home, filepath.Dir(home), "/etc", filepath.Join(home, ".ssh"), filepath.Join(home, ".config", "x")} {
		if roomFolderOK(bad) == nil {
			t.Errorf("%s no debía poder compartirse", bad)
		}
	}
	if err := roomFolderOK(t.TempDir()); err != nil {
		t.Errorf("una carpeta de proyecto sí: %v", err)
	}
}

func TestRegistrosDeContenedorSinSecretos(t *testing.T) {
	in := map[string]any{"lines": []any{
		"DB_PASSWORD=hunter2 ok",
		"Authorization: Bearer abcdefghijklmnop",
		"conectando a postgres://app:s3cr3t@db:5432/x",
		"clave AKIAABCDEFGHIJKLMNOP",
		"token: ghp_abcdefghijklmnopqrstuvwxyz",
		"-----BEGIN RSA PRIVATE KEY-----\nMIIE\n-----END RSA PRIVATE KEY-----",
		"todo normal en el puerto 8080",
	}}
	out, _ := json.Marshal(redactAny(in))
	for _, s := range []string{"hunter2", "abcdefghijklmnop", "s3cr3t", "AKIAABCDEFGHIJKLMNOP", "ghp_abc", "MIIE"} {
		if strings.Contains(string(out), s) {
			t.Errorf("se coló %q: %s", s, out)
		}
	}
	if !strings.Contains(string(out), "puerto 8080") || !strings.Contains(string(out), "postgres://app:") {
		t.Errorf("tapó de más: %s", out)
	}
}

func TestCancelarPeticionesDeInvitado(t *testing.T) {
	_, d1 := apiTrack("AAAA:1")
	defer d1()
	c2, d2 := apiTrack("AAAA:2")
	defer d2()
	c3, d3 := apiTrack("BBBB:1")
	defer d3()
	if n := apiCancelPrefix("AAAA:"); n != 2 {
		t.Fatalf("cortó %d, quería 2", n)
	}
	if c2.Err() == nil || c3.Err() != nil {
		t.Fatal("debía cortar sólo las del invitado AAAA")
	}
}
