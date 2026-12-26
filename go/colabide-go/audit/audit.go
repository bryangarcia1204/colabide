// Package audit escribe un registro de auditoría en JSON Lines (una línea por
// suceso: altas, permisos, transferencias, cuarentena). Sólo se añade al final.
package audit

import (
	"encoding/json"
	"os"
	"sync"
	"time"
)

type Log struct {
	mu   sync.Mutex
	path string
}

func Open(path string) *Log { return &Log{path: path} }

// Record añade un suceso. Los errores de escritura no detienen la app.
func (l *Log) Record(event string, fields map[string]any) {
	entry := map[string]any{"ts": time.Now().UTC().Format(time.RFC3339), "event": event}
	for k, v := range fields {
		entry[k] = v
	}
	b, err := json.Marshal(entry)
	if err != nil {
		return
	}
	l.mu.Lock()
	defer l.mu.Unlock()
	f, err := os.OpenFile(l.path, os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o600)
	if err != nil {
		return
	}
	defer f.Close()
	_, _ = f.Write(append(b, '\n'))
}
