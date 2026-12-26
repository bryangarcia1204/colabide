//go:build !pruebas

package exthost

import "encoding/json"

// En la versión final no se guarda nada de las respuestas de $getChildren.
func treeDebugNote(string, string, json.RawMessage, int, error) {}

// TreeDebugLast: siempre vacío en la versión final.
func TreeDebugLast() string { return "" }
