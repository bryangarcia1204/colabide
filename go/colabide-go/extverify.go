package main

import (
	"encoding/json"
	"fmt"
	"strings"
)

// verifyExtZip pasa el .zip de una extensión por la verificación de archivos
// recibidos del core; si no sale limpio, no se instala.
func (a *App) verifyExtZip(zipPath string) error {
	raw, err := a.core.Doc(map[string]any{"op": "verify_file", "path": zipPath})
	if err != nil {
		return err
	}
	var v struct {
		Verdict string   `json:"verdict"`
		Reasons []string `json:"reasons"`
	}
	b, _ := json.Marshal(raw)
	if err := json.Unmarshal(b, &v); err != nil {
		return err
	}
	if v.Verdict != "clean" {
		return fmt.Errorf("el .zip no pasó la verificación (%s): %s", v.Verdict, strings.Join(v.Reasons, "; "))
	}
	return nil
}
