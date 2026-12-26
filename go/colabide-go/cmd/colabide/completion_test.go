package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// Los scripts generados tienen que ser válidos para cada shell instalado.
func TestCompletionScripts(t *testing.T) {
	for _, sh := range []string{"bash", "zsh", "fish"} {
		s, err := completionScript(sh)
		if err != nil {
			t.Fatal(err)
		}
		for _, w := range []string{"room", "quarantine", "completion"} {
			if !strings.Contains(s, w) {
				t.Errorf("%s: falta %q", sh, w)
			}
		}
		bin, err := exec.LookPath(sh)
		if err != nil {
			t.Logf("%s no está instalado: sólo se genera", sh)
			continue
		}
		f := filepath.Join(t.TempDir(), "c."+sh)
		_ = os.WriteFile(f, []byte(s), 0o600)
		if out, err := exec.Command(bin, "-n", f).CombinedOutput(); err != nil {
			t.Errorf("%s -n: %v\n%s", sh, err, out)
		}
	}
	if _, err := completionScript("tcsh"); err == nil {
		t.Error("tcsh no debería estar soportado")
	}
}

// En bash, de verdad: lo que ofrece tras "colabide room p" y tras "perms X read,w".
func TestCompletionBashOfrece(t *testing.T) {
	if _, err := exec.LookPath("bash"); err != nil {
		t.Skip("sin bash")
	}
	s, _ := completionScript("bash")
	f := filepath.Join(t.TempDir(), "c.bash")
	_ = os.WriteFile(f, []byte(s), 0o600)
	script := "source " + f + "; COMP_WORDS=(colabide room p); COMP_CWORD=2; _colabide; echo \"${COMPREPLY[*]}\";" +
		"COMP_WORDS=(colabide -instance a room perms AB read,w); COMP_CWORD=6; _colabide; echo \"${COMPREPLY[*]}\""
	out, err := exec.Command("bash", "-c", script).CombinedOutput()
	if err != nil {
		t.Fatalf("%v: %s", err, out)
	}
	lines := strings.Split(strings.TrimSpace(string(out)), "\n")
	if len(lines) != 2 || lines[0] != "perms" || lines[1] != "read,write" {
		t.Fatalf("ofrece %q", lines)
	}
}
