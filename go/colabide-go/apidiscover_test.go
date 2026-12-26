package main

import (
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestDescubrirAPI(t *testing.T) {
	ctx := context.Background()
	mk := func(h http.HandlerFunc) *httptest.Server { return httptest.NewServer(h) }

	// OpenAPI 3 en /v3/api-docs (Spring), con servers relativo.
	oa := mk(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/v3/api-docs" {
			w.Header().Set("Content-Type", "application/json")
			io.WriteString(w, `{"openapi":"3.0.1","info":{"title":"Tienda","version":"2"},"servers":[{"url":"/api"}],"paths":{"/pedidos":{"get":{"summary":"Lista","tags":["pedidos"]},"post":{"operationId":"crear"}},"/pedidos/{id}":{"delete":{}}}}`)
			return
		}
		http.NotFound(w, r)
	})
	defer oa.Close()
	r, err := apiDiscover(ctx, oa.URL)
	if err != nil || r.Source != "openapi" || len(r.Endpoints) != 3 || r.Title != "Tienda 2" {
		t.Fatalf("openapi: %v %+v", err, r)
	}
	if r.Endpoints[0].URL != oa.URL+"/api/pedidos" || r.Endpoints[0].Method != "GET" || r.Endpoints[1].Summary != "crear" {
		t.Errorf("endpoints: %+v", r.Endpoints)
	}
	if r.Endpoints[2].URL != oa.URL+"/api/pedidos/{{id}}" {
		t.Errorf("parámetro de ruta: %s", r.Endpoints[2].URL)
	}
	col := discCollection(r)
	if reqs := col["requests"].([]apiReq); len(reqs) != 3 || reqs[2].Method != "DELETE" {
		t.Errorf("colección: %+v", col)
	}

	// Swagger 2 en YAML, sólo enlazado desde la página de Swagger UI.
	sw := mk(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/swagger-ui.html":
			io.WriteString(w, `<html><script>SwaggerUIBundle({ url: "/specs/mi-api.yaml" })</script></html>`)
		case "/specs/mi-api.yaml":
			io.WriteString(w, "swagger: '2.0'\ninfo:\n  title: Vieja\nbasePath: /v1\npaths:\n  /users:\n    get:\n      summary: Usuarios\n")
		default:
			http.NotFound(w, r)
		}
	})
	defer sw.Close()
	r, err = apiDiscover(ctx, sw.URL)
	if err != nil || r.Source != "swagger" || len(r.Endpoints) != 1 || !strings.HasSuffix(r.Endpoints[0].URL, "/v1/users") {
		t.Fatalf("swagger: %v %+v", err, r)
	}

	// GraphQL.
	gq := mk(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/graphql" && r.Method == "POST" {
			io.WriteString(w, `{"data":{"__schema":{"queryType":{"fields":[{"name":"usuarios","description":"todos"}]},"mutationType":{"fields":[{"name":"crearUsuario"}]}}}}`)
			return
		}
		http.NotFound(w, r)
	})
	defer gq.Close()
	r, err = apiDiscover(ctx, gq.URL)
	if err != nil || r.Source != "graphql" || len(r.Endpoints) != 2 || r.Endpoints[1].Method != "MUTATION" {
		t.Fatalf("graphql: %v %+v", err, r)
	}
	if reqs := discCollection(r)["requests"].([]apiReq); reqs[0].Method != "POST" || !strings.Contains(reqs[0].Body, "usuarios") {
		t.Errorf("graphql colección: %+v", reqs)
	}

	// WordPress.
	wp := mk(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/wp-json" {
			io.WriteString(w, `{"name":"Blog","routes":{"/wp/v2/posts":{"methods":["GET","POST"]}}}`)
			return
		}
		http.NotFound(w, r)
	})
	defer wp.Close()
	r, err = apiDiscover(ctx, wp.URL)
	if err != nil || r.Source != "wordpress" || len(r.Endpoints) != 2 {
		t.Fatalf("wordpress: %v %+v", err, r)
	}

	// Sin descripción: raíces que responden como API y sus enlaces; OPTIONS.
	var srv *httptest.Server
	srv = mk(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == "OPTIONS":
			w.Header().Set("Allow", "GET, POST")
		case r.URL.Path == "/api":
			w.Header().Set("Content-Type", "application/json")
			io.WriteString(w, `{"_links":{"clientes":{"href":"/api/clientes"}},"facturas_url":"`+srv.URL+`/api/facturas{?page}","fuera":"https://otro.example/x"}`)
		case r.URL.Path == "/v1":
			w.WriteHeader(401)
		case r.URL.Path == "/robots.txt":
			io.WriteString(w, "User-agent: *\nDisallow: /api/interna\nDisallow: /privado\n")
		default:
			http.NotFound(w, r)
		}
	})
	defer srv.Close()
	r, err = apiDiscover(ctx, srv.URL)
	if err != nil || r.Source != "apis" {
		t.Fatalf("apis: %v %+v", err, r)
	}
	got := map[string]bool{}
	for _, a := range r.APIs {
		got[strings.TrimPrefix(a.URL, srv.URL)] = true
	}
	for _, want := range []string{"/api", "/v1", "/api/clientes", "/api/facturas", "/api/interna"} {
		if !got[want] {
			t.Errorf("falta %s en %+v", want, r.APIs)
		}
	}
	if got["/privado"] || got["https://otro.example/x"] {
		t.Errorf("no debía: %+v", r.APIs)
	}
	if len(r.Endpoints) != 2 {
		t.Errorf("OPTIONS: %+v", r.Endpoints)
	}

	// Pasarela que contesta 401 a todo: no son APIs (sólo lo distinto a una ruta inventada).
	todo := mk(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		if r.URL.Path == "/v2" {
			io.WriteString(w, `{"version":2,"recursos":["a","b"]}`)
			return
		}
		w.WriteHeader(401)
		io.WriteString(w, `{"error":"unauthorized"}`)
	})
	defer todo.Close()
	r, err = apiDiscover(ctx, todo.URL)
	if err != nil || len(r.APIs) != 1 || !strings.HasSuffix(r.APIs[0].URL, "/v2") {
		t.Fatalf("catch-all: %v %+v", err, r.APIs)
	}

	// Nada.
	nada := mk(func(w http.ResponseWriter, r *http.Request) { io.WriteString(w, "<html>hola</html>") })
	defer nada.Close()
	r, err = apiDiscover(ctx, nada.URL)
	if err != nil || r.Source != "none" || r.Note == "" {
		t.Fatalf("nada: %v %+v", err, r)
	}
	if _, err := apiDiscover(ctx, "ftp://x"); err == nil {
		t.Error("ftp aceptado")
	}
}
