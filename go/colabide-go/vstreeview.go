package main

// Vistas de árbol de las extensiones de VS Code (TreeDataProvider) y panel de rendimiento del host.
// Los contenedores salen de contributes.viewsContainers (activitybar y panel) con alguna vista que
// no es webview; la clave «extensión/contenedor» es la misma que usan las vistas web laterales, así
// la UI pone un solo botón por contenedor aunque tenga de los dos tipos. Las filas se piden al
// host al desplegarlas (exthost/treeview.go) y los cambios llegan como «vscode_tree».

import (
	"context"
	"encoding/json"
	"errors"
	"sort"
	"strings"
	"sync"
	"time"

	"colabide/go/exthost"
	"colabide/go/ipc"
)

// TreeView: lo que pide el host para las vistas de árbol, a la UI.
func (b *vsxBridge) TreeView(ev exthost.TreeEvent) {
	b.a.notify("vscode_tree", ev)
}

type vsTreeView struct {
	ID   string `json:"id"`
	Name string `json:"name"`
}

// vsTreeContainer: un botón de la barra de actividad con vistas de árbol.
type vsTreeContainer struct {
	Key      string       `json:"key"` // «extensión/contenedor»
	Ext      string       `json:"ext"`
	ID       string       `json:"id"`
	Title    string       `json:"title"`
	Icon     string       `json:"icon,omitempty"`    // ruta absoluta dentro de la extensión
	Codicon  string       `json:"codicon,omitempty"` // «$(nombre)» del contenedor
	Views    []vsTreeView `json:"views"`
	WebViews []vsTreeView `json:"web_views,omitempty"` // el contenedor también tiene vistas web
}

// treeContainers: contenedores con vistas de árbol de una extensión (manifiesto ya traducido).
func treeContainers(e exthost.Ext) []vsTreeContainer {
	c, _ := e.Manifest["contributes"].(map[string]any)
	views, _ := c["views"].(map[string]any)
	if len(views) == 0 {
		return nil
	}
	extName, _ := e.Manifest["displayName"].(string)
	if extName == "" || strings.HasPrefix(extName, "%") {
		extName, _ = e.Manifest["name"].(string)
	}
	extIcon, _ := e.Manifest["icon"].(string)
	type decl struct{ title, icon string }
	declared := map[string]decl{}
	var order []string
	vc, _ := c["viewsContainers"].(map[string]any)
	for _, where := range []string{"activitybar", "panel"} {
		list, _ := vc[where].([]any)
		for _, x := range list {
			o, _ := x.(map[string]any)
			id, _ := o["id"].(string)
			if id == "" {
				continue
			}
			if _, ok := declared[id]; ok {
				continue
			}
			title, _ := o["title"].(string)
			icon, _ := o["icon"].(string)
			declared[id] = decl{title, icon}
			order = append(order, id)
		}
	}
	// Los contenedores de VS Code (explorer, scm, debug, test…) van después, por nombre.
	var rest []string
	for id := range views {
		if _, ok := declared[id]; !ok {
			rest = append(rest, id)
		}
	}
	sort.Strings(rest)
	var out []vsTreeContainer
	for _, id := range append(order, rest...) {
		list, _ := views[id].([]any)
		tc := vsTreeContainer{Key: e.ID + "/" + id, Ext: e.ID, ID: id}
		for _, x := range list {
			o, _ := x.(map[string]any)
			vid, _ := o["id"].(string)
			if vid == "" {
				continue
			}
			name, _ := o["name"].(string)
			if name == "" || strings.HasPrefix(name, "%") {
				name = vid
			}
			if t, _ := o["type"].(string); t == "webview" {
				tc.WebViews = append(tc.WebViews, vsTreeView{vid, name})
			} else {
				tc.Views = append(tc.Views, vsTreeView{vid, name})
			}
		}
		if len(tc.Views) == 0 {
			continue
		}
		if d, ok := declared[id]; ok {
			tc.Title = d.title
			if tc.Title == "" || strings.HasPrefix(tc.Title, "%") {
				tc.Title = extName
			}
			if strings.HasPrefix(d.icon, "$(") && strings.HasSuffix(d.icon, ")") {
				tc.Codicon = strings.TrimSuffix(strings.TrimPrefix(d.icon, "$("), ")")
			} else {
				tc.Icon = vsIconPath(e.Dir, d.icon)
			}
		} else {
			first := tc.Views[0].Name
			if len(tc.WebViews) > 0 {
				first = tc.WebViews[0].Name // como el botón de las vistas web
			}
			tc.Title = extName + " · " + first
			tc.Icon = vsIconPath(e.Dir, extIcon)
		}
		out = append(out, tc)
	}
	return out
}

// vsxTreeContainers: los de todas las extensiones con código y activadas.
func (a *App) vsxTreeContainers() []vsTreeContainer {
	out := []vsTreeContainer{}
	if vsxRuntime() == "" {
		return out // sin el host real no hay TreeDataProvider (el host ligero no los tiene)
	}
	inst, _ := a.vsInstalled()
	for _, e := range inst {
		if !e.Main || e.Disabled {
			continue
		}
		x, err := exthost.LoadExt(e.Dir)
		if err != nil {
			continue
		}
		x.ID = e.ID // el id en minúsculas, como lo usa el resto del IDE
		out = append(out, treeContainers(x)...)
	}
	return out
}

// vsxRunningMain: el hilo principal del host si ya está en marcha (sin arrancarlo).
func (a *App) vsxRunningMain() *exthost.Main {
	if h := a.vsxHost(); h != nil {
		return h.M
	}
	return nil
}

func (a *App) registerVSTreeViews() {
	h := a.srv.Handle
	type req struct {
		View     string   `json:"view"`
		Views    []string `json:"views"`
		Handle   string   `json:"handle"`
		Visible  bool     `json:"visible"`
		Expanded bool     `json:"expanded"`
	}
	h("vscode.tree_containers", func(context.Context, json.RawMessage) (any, error) {
		return map[string]any{"containers": a.vsxTreeContainers()}, nil
	})
	// Hijos de una fila (handle vacío = raíz). Arranca el host si hace falta (de forma perezosa).
	h("vscode.tree_children", func(ctx context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[req](raw)
		if err != nil {
			return nil, err
		}
		m, err := a.vsxMainReady()
		if err != nil {
			return nil, err
		}
		if p.Handle == "" {
			m.TreeVisible(p.View, true) // la UI pide la raíz al mostrar la vista
		}
		items, err := m.TreeChildren(p.View, p.Handle, ctx.Done())
		if err != nil {
			return nil, err
		}
		if items == nil {
			items = []exthost.TreeItem{}
		}
		out := map[string]any{"view": p.View, "handle": p.Handle, "items": items}
		if d := exthost.TreeDebugLast(); d != "" { // sólo con -tags pruebas (treedebug_on.go)
			out["debug"] = d
		}
		return out, nil
	})
	// La UI deja de mostrar (o vuelve a mostrar) vistas: no arranca el host para esto.
	h("vscode.tree_visible", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[req](raw)
		if err != nil {
			return nil, err
		}
		if m := a.vsxRunningMain(); m != nil {
			for _, v := range p.Views {
				m.TreeVisible(v, p.Visible)
			}
		}
		return map[string]any{}, nil
	})
	h("vscode.tree_expand", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[req](raw)
		if err != nil {
			return nil, err
		}
		if m := a.vsxRunningMain(); m != nil {
			m.TreeExpanded(p.View, p.Handle, p.Expanded)
		}
		return map[string]any{}, nil
	})
	h("vscode.tree_click", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[req](raw)
		if err != nil {
			return nil, err
		}
		m := a.vsxRunningMain()
		if m == nil {
			return nil, errors.New("el host de extensiones no está en marcha: vuelve a abrir la vista")
		}
		vsxIdleTouch()
		res, err := m.TreeClick(p.View, p.Handle)
		if err != nil {
			return nil, err
		}
		return map[string]any{"view": p.View, "handle": p.Handle, "result": res}, nil
	})
	h("vscode.perf", func(context.Context, json.RawMessage) (any, error) {
		return a.vsxPerf(), nil
	})
}

// ---------- rendimiento ----------

// vsxPerfPrev: la muestra anterior (para calcular la CPU como diferencia de ticks).
var vsxPerfPrev = struct {
	sync.Mutex
	at    time.Time
	pid   int
	ticks map[int]uint64
}{ticks: map[int]uint64{}}

type vsPerfExt struct {
	ID           string  `json:"id"`
	Name         string  `json:"name"`
	Active       bool    `json:"active"`
	ActivationMs float64 `json:"activation_ms"`
	Event        string  `json:"event,omitempty"`
	Calls        uint64  `json:"calls"`
	CPU          float64 `json:"cpu"`    // % de sus procesos propios (servidores de lenguaje…)
	RSSMB        float64 `json:"rss_mb"` // RAM de sus procesos propios
	Procs        int     `json:"procs"`
}

// vsxPerf: una muestra del host (la pide la UI cada 2 s sólo con la sección «Rendimiento» abierta).
func (a *App) vsxPerf() map[string]any {
	out := map[string]any{"running": false, "idle_minutes": a.vsxIdleMinutes(), "idle_stopped": vsxIdleStopped()}
	h := a.vsxHost()
	if h == nil {
		return out
	}
	pid := h.Pid()
	procs := exthost.ProcTree(pid)
	now := time.Now()
	vsxPerfPrev.Lock()
	dt := now.Sub(vsxPerfPrev.at)
	prev := vsxPerfPrev.ticks
	same := vsxPerfPrev.pid == pid && len(prev) > 0
	cur := make(map[int]uint64, len(procs))
	for _, p := range procs {
		cur[p.Pid] = p.Ticks
	}
	vsxPerfPrev.at, vsxPerfPrev.pid, vsxPerfPrev.ticks = now, pid, cur
	vsxPerfPrev.Unlock()
	cpuOf := func(p exthost.ProcInfo) float64 {
		if t, ok := prev[p.Pid]; ok && same {
			return exthost.CPUPercent(t, p.Ticks, dt)
		}
		return 0
	}
	dirs := h.ExtDirs()
	own := map[string]*vsPerfExt{}
	var cpu, hostCPU float64
	var rss, hostRSS int64
	for _, p := range procs {
		c := cpuOf(p)
		cpu += c
		rss += p.RSSKB
		if id := exthost.ProcOwner(p.Cmd, dirs); id != "" {
			e := own[id]
			if e == nil {
				e = &vsPerfExt{ID: id}
				own[id] = e
			}
			e.CPU += c
			e.RSSMB += float64(p.RSSKB) / 1024
			e.Procs++
			continue
		}
		hostCPU += c
		hostRSS += p.RSSKB
	}
	names := map[string]string{}
	if inst, _ := a.vsInstalled(); inst != nil {
		for _, e := range inst {
			names[strings.ToLower(e.ID)] = e.Name
		}
	}
	perf := h.Perf()
	exts := []vsPerfExt{}
	seen := map[string]bool{}
	for _, pe := range perf.Exts {
		e := vsPerfExt{ID: pe.ID, Active: pe.Active, ActivationMs: pe.ActivationMs, Event: pe.Event, Calls: pe.Calls}
		if o := own[pe.ID]; o != nil {
			e.CPU, e.RSSMB, e.Procs = o.CPU, o.RSSMB, o.Procs
		}
		seen[pe.ID] = true
		exts = append(exts, e)
	}
	for id, o := range own {
		if !seen[id] {
			exts = append(exts, *o)
		}
	}
	for i := range exts {
		exts[i].Name = names[exts[i].ID]
		if exts[i].Name == "" {
			exts[i].Name = exts[i].ID
		}
	}
	uptime := 0.0
	if !perf.Since.IsZero() {
		uptime = now.Sub(perf.Since).Seconds()
	}
	out["running"] = true
	out["pid"] = pid
	out["cpu"] = cpu
	out["rss_mb"] = float64(rss) / 1024
	out["host_cpu"] = hostCPU
	out["host_rss_mb"] = float64(hostRSS) / 1024
	out["procs"] = len(procs)
	out["first"] = !same // la CPU sale en la segunda muestra
	out["uptime_s"] = uptime
	out["total_calls"] = perf.Total
	out["exts"] = exts
	return out
}
