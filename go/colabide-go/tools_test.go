package main

import (
	"crypto/hmac"
	"crypto/sha256"
	"encoding/base64"
	"fmt"
	"net"
	"os"
	"strings"
	"testing"
)

func TestToolJSONYAML(t *testing.T) {
	r, _ := toolJSON(`{"b":1,"a":[1,2]}`, "format")
	if !strings.Contains(r["out"].(string), "\n  \"b\": 1") {
		t.Fatal(r)
	}
	r, _ = toolJSON("{\n\"a\": 1,\n}", "format")
	if !strings.Contains(fmt.Sprint(r["error"]), "línea") {
		t.Fatal(r)
	}
	r, _ = toolJSON(`{"b":1,"a":{"x":true}}`, "to_yaml")
	y := r["out"].(string)
	if !strings.Contains(y, "x: true") {
		t.Fatal(y)
	}
	r, _ = toolJSON(y, "from_yaml")
	if !strings.Contains(r["out"].(string), `"x": true`) {
		t.Fatal(r)
	}
	r, _ = toolJSON(`{"b":1,"a":2}`, "sort")
	if strings.Index(r["out"].(string), "a") > strings.Index(r["out"].(string), "b") {
		t.Fatal(r)
	}
}

func TestToolJWT(t *testing.T) {
	enc := base64.RawURLEncoding.EncodeToString
	h, p := enc([]byte(`{"alg":"HS256","typ":"JWT"}`)), enc([]byte(`{"sub":"ana","exp":1000}`))
	m := hmac.New(sha256.New, []byte("clave"))
	m.Write([]byte(h + "." + p))
	tok := h + "." + p + "." + enc(m.Sum(nil))
	r, _ := toolJWT("Bearer "+tok, "clave")
	if r["valid"] != true || r["expired"] != true || !strings.Contains(r["payload"].(string), "ana") {
		t.Fatal(r)
	}
	if r, _ := toolJWT(tok, "otra"); r["valid"] != false || !strings.Contains(r["notes"].(string), "INCORRECTA") {
		t.Fatal(r)
	}
	if r, _ := toolJWT("no.es", ""); r["error"] == nil {
		t.Fatal(r)
	}
}

func TestToolCodecHash(t *testing.T) {
	for op, want := range map[string]string{"b64enc": "w7Egeg==", "urlenc": "%C3%B1+z", "hexenc": "c3b1207a", "htmlenc": "ñ z"} {
		if got, _ := toolCodec("ñ z", op); got != want {
			t.Errorf("%s: %q", op, got)
		}
	}
	if got, _ := toolCodec("w7Egeg", "b64dec"); got != "ñ z" {
		t.Error(got)
	}
	if h := toolHash("abc"); h["sha256"] != "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad" || h["md5"] != "900150983cd24fb0d6963f7d28e17f72" {
		t.Error(h)
	}
}

func TestToolDiff(t *testing.T) {
	r, err := toolDiff("a\nb\nc\nd", "a\nB\nc\nd\ne", false)
	if err != nil {
		t.Fatal(err)
	}
	var s []string
	for _, l := range r["lines"].([]diffLine) {
		s = append(s, l.Kind+l.Text)
	}
	if strings.Join(s, "|") != " a|-b|+B| c| d|+e" || r["added"] != 2 || r["removed"] != 1 {
		t.Fatal(s, r)
	}
	if r, _ := toolDiff("x", "y", false); len(r["lines"].([]diffLine)) != 2 {
		t.Fatal(r)
	}
	if r, _ := toolDiff("a  b", "a b", true); r["added"] != 0 {
		t.Fatal(r)
	}
	if r, _ := toolDiff("", "", false); r["added"] != 0 {
		t.Fatal(r)
	}
}

func TestToolPorts(t *testing.T) {
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Skip(err)
	}
	defer l.Close()
	port := l.Addr().(*net.TCPAddr).Port
	rows, _ := toolPorts()
	found := false
	for _, r := range rows {
		if r.Port == port && r.PID == os.Getpid() && r.Mine && r.Addr == "127.0.0.1" && !r.Public {
			found = true
		}
	}
	if !found {
		t.Fatalf("no veo mi puerto %d: %v", port, rows)
	}
	if toolKill(os.Getpid()) == nil || toolKill(1) == nil {
		t.Fatal("no debería pararse a sí mismo ni a init")
	}
}

func TestToolEnv(t *testing.T) {
	src := "# base de datos\nexport DB_HOST=localhost\nDB_PASSWORD=\"con espacio\"\nPUERTO=8080\n\nAPI_URL=https://u:p@h/x\n"
	rows := envParse([]byte(src))
	sec := map[string]bool{}
	for _, r := range rows {
		if r.Key != "" {
			sec[r.Key] = r.Secret
		}
	}
	if !sec["DB_PASSWORD"] || sec["DB_HOST"] || sec["PUERTO"] || !sec["API_URL"] {
		t.Fatal(sec)
	}
	out := envFormat(rows)
	if !strings.Contains(out, "# base de datos\n") || !strings.Contains(out, "DB_PASSWORD=\"con espacio\"") {
		t.Fatal(out)
	}
	if again := envParse([]byte(out)); fmt.Sprint(again) != fmt.Sprint(rows) {
		t.Fatalf("no es estable:\n%v\n%v", again, rows)
	}
	for _, bad := range []string{"../.env", ".envx", "env", ".env/../x", ".env.a/b"} {
		if envFileRe.MatchString(bad) {
			t.Error(bad)
		}
	}
}
