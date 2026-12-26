package main

// Apagado por inactividad del host de extensiones: si durante vscode_idle_minutes (ui.json; 10 por
// defecto, 0 = nunca) no hay archivos abiertos que interesen a alguna extensión activa, ni vistas
// web o de árbol a la vista, ni terminales de extensiones, ni comandos en marcha, se para el host y
// se libera su RAM. Vuelve a arrancar solo (vsxEnsure) al abrir un archivo, ejecutar un comando de
// extensión o abrir una de sus vistas. La comprobación es barata (cada 30 s, sólo con el host vivo).

import (
	"encoding/json"
	"fmt"
	"log"
	"os"
	"path/filepath"
	"sync"
	"time"

	"colabide/go/exthost"
)

const vsxIdleDefaultMin = 10

// vsxIdleEvery: cada cuánto se mira si el host sigue haciendo falta.
var vsxIdleEvery = 30 * time.Second

var vsxIdle = struct {
	sync.Mutex
	touched time.Time // último uso pedido desde el IDE (abrir archivo, comando, vista)
	stopped bool      // el host está parado por inactividad
}{}

// vsxIdleTouch: alguien acaba de usar las extensiones.
func vsxIdleTouch() {
	vsxIdle.Lock()
	vsxIdle.touched = time.Now()
	vsxIdle.Unlock()
}

func vsxIdleStopped() bool {
	vsxIdle.Lock()
	defer vsxIdle.Unlock()
	return vsxIdle.stopped
}

// vsxIdleMinutes: vscode_idle_minutes de ui.json (lo escribe la UI); 10 si no está.
func (a *App) vsxIdleMinutes() int {
	b, err := os.ReadFile(filepath.Join(a.dataDir, "ui.json"))
	if err != nil || len(b) > 4<<20 {
		return vsxIdleDefaultMin
	}
	var v struct {
		Min *float64 `json:"vscode_idle_minutes"`
	}
	if json.Unmarshal(b, &v) != nil || v.Min == nil {
		return vsxIdleDefaultMin
	}
	n := int(*v.Min)
	switch {
	case n < 0:
		return 0
	case n > 24*60:
		return 24 * 60
	}
	return n
}

// vsxIdleUse: lo que mantiene vivo el host.
type vsxIdleUse struct {
	Docs, Webviews, Trees, Terms, Waiting int
}

func (u vsxIdleUse) busy() bool {
	return u.Docs+u.Webviews+u.Trees+u.Terms+u.Waiting > 0
}

func (u vsxIdleUse) String() string {
	return fmt.Sprintf("archivos=%d vistas_web=%d arboles=%d terminales=%d en_marcha=%d", u.Docs, u.Webviews, u.Trees, u.Terms, u.Waiting)
}

// vsxIdleDue: ¿toca parar? (minutes 0 = nunca)
func vsxIdleDue(last, now time.Time, minutes int) bool {
	return minutes > 0 && now.Sub(last) >= time.Duration(minutes)*time.Minute
}

// vsxIdleUsage: lo que ahora mismo usa el host.
func (a *App) vsxIdleUsage(h *exthost.Host) vsxIdleUse {
	var u vsxIdleUse
	if h.M != nil {
		for _, rel := range a.vsxOpenDocs() {
			if h.M.Interested(a.vsxAbs(rel)) {
				u.Docs++
			}
		}
		u.Webviews = h.M.OpenWebviews()
		u.Trees = h.M.TreeVisibleCount()
	}
	vsxTerms.Lock()
	tids := make([]string, 0, len(vsxTerms.byExt))
	for _, tid := range vsxTerms.byExt {
		tids = append(tids, tid)
	}
	vsxTerms.Unlock()
	termMgr.mu.Lock()
	for _, tid := range tids {
		if termMgr.byID[tid] != nil {
			u.Terms++
		}
	}
	termMgr.mu.Unlock()
	u.Waiting = h.Waiting()
	return u
}

// vsxIdleWatch: vigila un host recién arrancado hasta que termina o se para por inactividad.
func (a *App) vsxIdleWatch(h *exthost.Host) {
	vsxIdle.Lock()
	vsxIdle.stopped = false
	vsxIdle.Unlock()
	t := time.NewTicker(vsxIdleEvery)
	defer t.Stop()
	last := time.Now()
	for {
		select {
		case <-h.Done():
			return
		case <-t.C:
		}
		if a.vsxHost() != h {
			return
		}
		now := time.Now()
		vsxIdle.Lock()
		if vsxIdle.touched.After(last) {
			last = vsxIdle.touched
		}
		vsxIdle.Unlock()
		mins := a.vsxIdleMinutes()
		if u := a.vsxIdleUsage(h); u.busy() || mins <= 0 {
			last = now
			continue
		}
		if vsxIdleDue(last, now, mins) {
			a.vsxIdleStop(h, mins)
			return
		}
	}
}

// vsxIdleStop para el host (lo que registró se retira como al reiniciar) y avisa a la persona.
func (a *App) vsxIdleStop(h *exthost.Host, mins int) {
	vsx.mu.Lock()
	if vsx.h != h || vsx.starting {
		vsx.mu.Unlock()
		return
	}
	vsx.h = nil
	vsx.mu.Unlock()
	vsxIdle.Lock()
	vsxIdle.stopped = true
	vsxIdle.Unlock()
	h.Stop()
	text := fmt.Sprintf("Host de extensiones en pausa tras %d min sin uso (libera su memoria). Vuelve a arrancar solo al abrir un archivo, ejecutar un comando de una extensión o abrir una de sus vistas.", mins)
	log.Printf("exthost: %s", text)
	a.notify("vscode_output", map[string]any{"channel": "Extensiones", "text": text + "\n"})
	a.notify("vscode_changed", map[string]any{"idle_stopped": true})
}
