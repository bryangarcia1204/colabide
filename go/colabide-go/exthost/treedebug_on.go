//go:build pruebas

package exthost

// Registro de depuración de las vistas de árbol: sólo en la versión de pruebas (-tags pruebas).
// Guarda el último resultado (o error) de ExtHostTreeViews.$getChildren para el estado de la guía.

import (
	"encoding/json"
	"fmt"
	"sync"
)

var treeDebug struct {
	sync.Mutex
	last string
}

func treeDebugNote(view, handle string, raw json.RawMessage, n int, err error) {
	s := fmt.Sprintf("$getChildren vista=%s fila=%q", view, handle)
	if err != nil {
		s += " error=" + err.Error()
	} else {
		r := string(raw)
		if len(r) > 400 {
			r = r[:400] + "…"
		}
		s += fmt.Sprintf(" filas=%d bytes=%d respuesta=%s", n, len(raw), r)
	}
	treeDebug.Lock()
	treeDebug.last = s
	treeDebug.Unlock()
}

// TreeDebugLast: el último $getChildren (vacío si aún no hubo ninguno).
func TreeDebugLast() string {
	treeDebug.Lock()
	defer treeDebug.Unlock()
	return treeDebug.last
}
