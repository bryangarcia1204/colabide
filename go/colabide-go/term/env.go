package term

import (
	"os"
	"strings"
)

// SafeEnv: el entorno mínimo para lo que corre aislado. Nada de claves, tokens, agentes SSH,
// bus de sesión (D-Bus deja lanzar procesos fuera del aislamiento) ni sockets del escritorio.
func SafeEnv() []string {
	keep := map[string]bool{"PATH": true, "LANG": true, "LANGUAGE": true, "TERM": true, "COLORTERM": true, "TZ": true,
		"HOME": true, "USER": true, "LOGNAME": true, "SHELL": true, "TMPDIR": true, "NODE_OPTIONS": true}
	out := []string{}
	for _, kv := range os.Environ() {
		k, _, _ := strings.Cut(kv, "=")
		if keep[k] || strings.HasPrefix(k, "LC_") || strings.HasPrefix(k, "COLABIDE_") {
			out = append(out, kv)
		}
	}
	return out
}
