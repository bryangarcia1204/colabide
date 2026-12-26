//go:build linux

package term

import (
	"bytes"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestPTYEcoYTamaño(t *testing.T) {
	p, err := Start(exec.Command("/bin/sh", "-c", "stty size; read x; echo \"hola $x\""), 100, 30)
	if err != nil {
		t.Fatal(err)
	}
	defer p.Master.Close()
	_, _ = p.Master.Write([]byte("mundo\n"))
	var out bytes.Buffer
	buf := make([]byte, 4096)
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) && !strings.Contains(out.String(), "hola mundo") {
		_ = p.Master.SetReadDeadline(time.Now().Add(500 * time.Millisecond))
		n, _ := p.Master.Read(buf)
		out.Write(buf[:n])
	}
	_ = p.Cmd.Wait()
	if !strings.Contains(out.String(), "30 100") || !strings.Contains(out.String(), "hola mundo") {
		t.Fatalf("salida: %q", out.String())
	}
}

// El aislamiento se prueba relanzando el binario de test (como hace colabide-go).
func TestMain(m *testing.M) {
	if len(os.Args) > 1 && os.Args[1] == "sandbox-exec" {
		if err := SandboxMain(os.Args[2:]); err != nil {
			os.Stderr.WriteString(err.Error())
			os.Exit(97)
		}
	}
	os.Exit(m.Run())
}

func TestSandbox(t *testing.T) {
	if landlockABI() < 1 {
		t.Skip("sin Landlock en este núcleo")
	}
	proj := t.TempDir()
	home, _ := os.UserHomeDir()
	secret := filepath.Join(home, ".colabide-prueba-sandbox")
	_ = os.WriteFile(secret, []byte("secreto"), 0o600)
	defer os.Remove(secret)
	self, _ := os.Executable()
	script := "echo ok > dentro.txt && cat dentro.txt; " +
		"(echo x > " + filepath.Join(home, ".colabide-prueba-escritura") + ") 2>/dev/null && echo FUERA-ESCRITO; " +
		"cat " + secret + " 2>/dev/null && echo SECRETO-LEIDO; " +
		"unshare -U true 2>/dev/null && echo UNSHARE-OK; echo fin"
	cmd := exec.Command(self, SandboxArgs(self, proj, []string{"/bin/sh", "-c", script})[1:]...)
	cmd.Dir = proj
	out, err := cmd.CombinedOutput()
	s := string(out)
	if err != nil {
		t.Fatalf("%v: %s", err, s)
	}
	os.Remove(filepath.Join(home, ".colabide-prueba-escritura"))
	if !strings.Contains(s, "ok") || !strings.Contains(s, "fin") {
		t.Fatalf("no funcionó dentro del proyecto: %q", s)
	}
	for _, bad := range []string{"FUERA-ESCRITO", "SECRETO-LEIDO", "UNSHARE-OK"} {
		if strings.Contains(s, bad) {
			t.Errorf("el aislamiento dejó pasar %s: %q", bad, s)
		}
	}
}
