//go:build pruebas

// Usa el motor de contenedores y el kubectl falsos (ganchos de pruebas): sólo con -tags pruebas.

package main

import (
	"context"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
)

// Motor falso (API de Docker/Podman) en un socket unix temporal: no toca contenedores reales.
func fakeEngine(t *testing.T) (*[]string, func()) {
	dir := t.TempDir()
	sock := filepath.Join(dir, "motor.sock")
	ln, err := net.Listen("unix", sock)
	if err != nil {
		t.Fatal(err)
	}
	var mu sync.Mutex
	calls := []string{}
	cpu := uint64(0)
	mux := http.NewServeMux()
	mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		calls = append(calls, r.Method+" "+r.URL.RequestURI())
		mu.Unlock()
		p := r.URL.Path
		switch {
		case p == "/version":
			fmt.Fprint(w, `{"Version":"6.2.1","Components":[{"Name":"Podman Engine","Version":"6.2.1"}]}`)
		case p == "/containers/json":
			fmt.Fprint(w, `[{"Id":"aaa111","Names":["/web"],"Image":"nginx","State":"exited","Status":"Exited (0)","Ports":[]},
				{"Id":"bbb222","Names":["/db"],"Image":"postgres","State":"running","Status":"Up 2 hours","Ports":[{"IP":"127.0.0.1","PrivatePort":5432,"PublicPort":55432,"Type":"tcp"}]}]`)
		case p == "/containers/bbb222/json":
			fmt.Fprint(w, `{"Id":"bbb222","Name":"/db","State":{"Status":"running"},"Config":{"Image":"postgres","Env":["POSTGRES_PASSWORD=s3cr3t","PGDATA=/data","API_TOKEN=t0k"]},"Mounts":[{"Type":"volume","Name":"pgdata","Destination":"/data","RW":true}]}`)
		case p == "/containers/bbb222/logs":
			frame := func(kind byte, s string) []byte {
				h := make([]byte, 8)
				h[0] = kind
				binary.BigEndian.PutUint32(h[4:], uint32(len(s)))
				return append(h, s...)
			}
			out := frame(1, "2026-12-24T10:00:00.100000000Z listo\n")
			out = append(out, frame(2, "2026-12-24T10:00:01.500000000Z aviso\n")...)
			_, _ = w.Write(out)
		case p == "/containers/bbb222/stats":
			mu.Lock()
			cpu += 50_000_000
			c := cpu
			mu.Unlock()
			fmt.Fprintf(w, `{"cpu_stats":{"cpu_usage":{"total_usage":%d},"system_cpu_usage":%d,"online_cpus":4},"memory_stats":{"usage":1048576,"limit":4194304},"networks":{"eth0":{"rx_bytes":10,"tx_bytes":20}},"pids_stats":{"current":7}}`, c, c*10)
		case p == "/containers/aaa111/start", p == "/containers/bbb222/stop":
			w.WriteHeader(204)
		case p == "/containers/bbb222" && r.Method == "DELETE":
			w.WriteHeader(409)
			fmt.Fprint(w, `{"message":"el contenedor está en marcha"}`)
		default:
			w.WriteHeader(404)
			fmt.Fprint(w, `{"message":"no existe"}`)
		}
	})
	srv := &http.Server{Handler: mux}
	go func() { _ = srv.Serve(ln) }()
	t.Setenv("COLABIDE_CONTAINER_SOCK", sock)
	ctrForget()
	return &calls, func() { _ = srv.Close(); ctrForget() }
}

func TestCtrMotorFalso(t *testing.T) {
	calls, stop := fakeEngine(t)
	defer stop()
	ctx := context.Background()
	e, err := ctrFind(ctx)
	if err != nil || e.Name != "podman" || e.Version != "6.2.1" {
		t.Fatalf("%+v %v", e, err)
	}
	list, err := ctrList(ctx)
	if err != nil || len(list) != 2 || list[0].Name != "db" || list[0].Ports != "127.0.0.1:55432→5432" || list[1].Name != "web" {
		t.Fatalf("%+v %v", list, err)
	}
	// Detalle: secretos tapados salvo que se pidan.
	in, _ := ctrInspect(ctx, "bbb222", true)
	env := fmt.Sprint(in.(map[string]any)["env"])
	if strings.Contains(env, "s3cr3t") || strings.Contains(env, "t0k") || !strings.Contains(env, "PGDATA=/data") {
		t.Fatalf("env: %s", env)
	}
	in, _ = ctrInspect(ctx, "bbb222", false)
	if !strings.Contains(fmt.Sprint(in.(map[string]any)["env"]), "s3cr3t") {
		t.Fatal("reveal")
	}
	// Registros: tramas stdout/stderr; con since sólo lo nuevo.
	lg, err := ctrLogs(ctx, ctrLogArgs{ID: "bbb222"})
	m := lg.(map[string]any)
	if err != nil || m["text"] != "listo\naviso\n" || m["last"] != "2026-12-24T10:00:01.500000000Z" {
		t.Fatalf("%v %v", lg, err)
	}
	lg, _ = ctrLogs(ctx, ctrLogArgs{ID: "bbb222", Since: "2026-12-24T10:00:00.100000000Z"})
	if lg.(map[string]any)["text"] != "aviso\n" {
		t.Fatalf("since: %v", lg)
	}
	// Consumo: la CPU sale de la diferencia entre dos medidas.
	s1, _ := ctrStats(ctx, "bbb222")
	s2, _ := ctrStats(ctx, "bbb222")
	if s1.(map[string]any)["cpu"] != -1.0 || s2.(map[string]any)["cpu"] != 40.0 || s2.(map[string]any)["pids"] != uint64(7) {
		t.Fatalf("%v %v", s1, s2)
	}
	// Acciones.
	if err := ctrAction(ctx, ctrActionArgs{ID: "aaa111", Op: "start"}); err != nil {
		t.Fatal(err)
	}
	if err := ctrAction(ctx, ctrActionArgs{ID: "bbb222", Op: "remove"}); err == nil || !strings.Contains(err.Error(), "en marcha") {
		t.Fatalf("remove: %v", err)
	}
	for _, bad := range []string{"../../images/x", "a/b", "-rf", "", "a?force=1"} {
		if err := ctrAction(ctx, ctrActionArgs{ID: bad, Op: "stop"}); err == nil || !strings.Contains(err.Error(), "no válido") {
			t.Fatalf("%q: %v", bad, err)
		}
	}
	if err := ctrAction(ctx, ctrActionArgs{ID: "aaa111", Op: "kill"}); err == nil {
		t.Fatal("kill")
	}
	joined := strings.Join(*calls, "\n")
	if !strings.Contains(joined, "POST /containers/aaa111/start") || strings.Contains(joined, "force") {
		t.Fatalf("llamadas: %s", joined)
	}
}

func TestK8sKubectlFalso(t *testing.T) {
	dir := t.TempDir()
	bin := filepath.Join(dir, "kubectl")
	log := filepath.Join(dir, "args")
	script := "#!/bin/sh\necho \"$@\" >> " + log + "\n" + `case "$*" in
  *"get-contexts"*) echo kind-dev; echo prod ;;
  *"current-context"*) echo kind-dev ;;
  *"get pods"*) echo '{"items":[{"metadata":{"name":"api-7d9","namespace":"default","creationTimestamp":"2026-12-24T09:00:00Z"},"spec":{"nodeName":"n1"},"status":{"phase":"Running","containerStatuses":[{"ready":true,"restartCount":2},{"ready":false,"restartCount":1}]}}]}' ;;
  *"logs"*) echo "hola desde el pod" ;;
  *"delete"*) echo borrado ;;
  *) echo "orden rara" >&2; exit 1 ;;
esac
`
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("COLABIDE_KUBECTL", bin)
	ctx := context.Background()
	c, err := k8sContexts(ctx)
	if err != nil || fmt.Sprint(c) != "map[contexts:[kind-dev prod] current:kind-dev installed:true]" {
		t.Fatalf("%v %v", c, err)
	}
	pods, err := k8sPods(ctx, k8sArgs{Context: "kind-dev"})
	b, _ := json.Marshal(pods)
	if err != nil || !strings.Contains(string(b), `"ready":"1/2"`) || !strings.Contains(string(b), `"restarts":3`) {
		t.Fatalf("%s %v", b, err)
	}
	lg, err := k8sLogs(ctx, k8sArgs{Context: "kind-dev", Namespace: "default", Pod: "api-7d9"})
	if err != nil || lg.(map[string]any)["text"] != "hola desde el pod\n" {
		t.Fatalf("%v %v", lg, err)
	}
	if err := k8sDelete(ctx, k8sArgs{Namespace: "default", Pod: "api-7d9"}); err != nil {
		t.Fatal(err)
	}
	// Nada que parezca una opción de kubectl se cuela.
	for _, p := range []k8sArgs{{Context: "--kubeconfig=/x", Namespace: "default", Pod: "a"}, {Namespace: "default", Pod: "--all"}, {Namespace: "-n", Pod: "a"}} {
		if _, err := k8sLogs(ctx, p); err == nil {
			t.Fatalf("aceptó %+v", p)
		}
	}
	args, _ := os.ReadFile(log)
	if !strings.Contains(string(args), "--context=kind-dev get pods -A -o json") || !strings.Contains(string(args), "--namespace=default delete pod api-7d9") {
		t.Fatalf("args: %s", args)
	}
}

func TestCtrDelProyecto(t *testing.T) {
	proj := t.TempDir()
	otro := t.TempDir()
	_ = os.MkdirAll(filepath.Join(proj, "src"), 0o755)
	rows := []ctrRow{
		{Name: "web", labels: map[string]string{"com.docker.compose.project.working_dir": proj}},
		{Name: "api", binds: []string{filepath.Join(proj, "src")}},
		{Name: "ajeno", binds: []string{otro}},
		{Name: "truco", binds: []string{proj + "/../" + filepath.Base(otro)}},
		{Name: "prefijo", binds: []string{proj + "-copia"}},
		{Name: "a-mano"},
		{Name: "db-personal"},
	}
	ctrMark(rows, proj, map[string]bool{"a-mano": true})
	got := map[string]string{}
	for _, r := range rows {
		got[r.Name] = r.Project
	}
	want := map[string]string{"web": "compose", "api": "carpeta", "ajeno": "", "truco": "", "prefijo": "", "a-mano": "compartido", "db-personal": ""}
	for k, v := range want {
		if got[k] != v {
			t.Errorf("%s: %q, quería %q", k, got[k], v)
		}
	}
	// Sin proyecto abierto, ninguno.
	ctrMark(rows, "", map[string]bool{"a-mano": true})
	for _, r := range rows {
		if r.Project != "" {
			t.Fatalf("%s sin proyecto", r.Name)
		}
	}
}
