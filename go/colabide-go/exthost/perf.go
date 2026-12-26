package exthost

// Rendimiento del host de extensiones: llamadas RPC (en total y por extensión cuando se sabe quién
// la origina), tiempos de activación y CPU/RAM del proceso node y de sus hijos leyendo /proc. Aquí
// no se sondea nada: la UI pide una muestra cada 2 s sólo mientras la sección «Rendimiento» está
// abierta, y contar una llamada es un incremento con un candado.

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"
)

// rpcStats: contadores de un host (las llamadas del host al «main thread»).
type rpcStats struct {
	mu    sync.Mutex
	since time.Time
	total uint64
	byExt map[string]uint64
	acts  map[string]Activation
}

// Activation: cuánto tardó una extensión en activarse y por qué evento.
type Activation struct {
	Ms    float64 `json:"ms"`
	Event string  `json:"event,omitempty"`
}

func (s *rpcStats) count(ext string) {
	s.mu.Lock()
	if s.since.IsZero() {
		s.since = time.Now()
	}
	s.total++
	if ext != "" {
		if s.byExt == nil {
			s.byExt = map[string]uint64{}
		}
		s.byExt[strings.ToLower(ext)]++
	}
	s.mu.Unlock()
}

// addExt: la llamada ya contada en el total era de esta extensión (lo sabe quien la atiende).
func (s *rpcStats) addExt(ext string) {
	if ext == "" {
		return
	}
	s.mu.Lock()
	if s.byExt == nil {
		s.byExt = map[string]uint64{}
	}
	s.byExt[strings.ToLower(ext)]++
	s.mu.Unlock()
}

// activated: MainThreadExtensionService.$onDidActivateExtension(id, codeLoadingTime,
// activateCallTime, activateResolvedTime, activationReason).
func (s *rpcStats) activated(args []json.RawMessage) {
	var id struct{ Value string }
	argAny(args, 0, &id)
	if id.Value == "" {
		return
	}
	var ms float64
	for i := 1; i <= 3; i++ {
		var t float64
		argAny(args, i, &t)
		if t > 0 {
			ms += t
		}
	}
	var reason struct {
		ActivationEvent string `json:"activationEvent"`
		Startup         bool   `json:"startup"`
	}
	argAny(args, 4, &reason)
	ev := reason.ActivationEvent
	if ev == "" && reason.Startup {
		ev = "*"
	}
	s.mu.Lock()
	if s.acts == nil {
		s.acts = map[string]Activation{}
	}
	s.acts[strings.ToLower(id.Value)] = Activation{Ms: ms, Event: ev}
	s.mu.Unlock()
}

// extArgPos: llamadas que llevan el id de la extensión como texto en un argumento fijo.
var extArgPos = map[string]int{
	"MainThreadStatusBar.$setEntry":                 2,
	"MainThreadStorage.$initializeExtensionStorage": 1,
	"MainThreadStorage.$setValue":                   1,
	"MainThreadSecretState.$getPassword":            0,
	"MainThreadSecretState.$setPassword":            0,
	"MainThreadSecretState.$deletePassword":         0,
	"MainThreadSecretState.$getKeys":                0,
	"MainThreadOutputService.$register":             3,
}

// extOfCall: qué extensión origina una llamada, si se puede saber barato: por posición conocida
// o porque algún argumento pequeño lleva un ExtensionIdentifier ({value, _lower}).
func extOfCall(proxy, method string, args []json.RawMessage) string {
	if i, ok := extArgPos[proxy+"."+method]; ok {
		if s := argStr(args, i); s != "" {
			return s
		}
	}
	for _, a := range args {
		if len(a) > 4096 || !bytes.Contains(a, []byte(`"_lower"`)) {
			continue
		}
		var v any
		if json.Unmarshal(a, &v) == nil {
			if id := findExtIdent(v, 0); id != "" {
				return id
			}
		}
	}
	return ""
}

func findExtIdent(v any, depth int) string {
	m, ok := v.(map[string]any)
	if !ok || depth > 3 {
		return ""
	}
	if _, ok := m["_lower"].(string); ok {
		if s, ok := m["value"].(string); ok {
			return s
		}
	}
	keys := make([]string, 0, len(m))
	for k := range m {
		keys = append(keys, k)
	}
	sort.Strings(keys) // siempre el mismo resultado
	for _, k := range keys {
		if id := findExtIdent(m[k], depth+1); id != "" {
			return id
		}
	}
	return ""
}

// PerfExt: lo que se sabe de una extensión en este host.
type PerfExt struct {
	ID           string  `json:"id"`
	Calls        uint64  `json:"calls"`
	Active       bool    `json:"active"`
	ActivationMs float64 `json:"activation_ms"`
	Event        string  `json:"event,omitempty"`
}

// Perf: contadores del host desde que arrancó.
type Perf struct {
	Since time.Time
	Total uint64
	Exts  []PerfExt // las activas y las que hicieron alguna llamada, las que más llaman primero
}

func (h *Host) Perf() Perf {
	active := map[string]bool{}
	for _, id := range h.Active() {
		active[strings.ToLower(id)] = true
	}
	s := &h.R.stats
	s.mu.Lock()
	p := Perf{Since: s.since, Total: s.total}
	seen := map[string]bool{}
	add := func(id string) {
		if seen[id] {
			return
		}
		seen[id] = true
		a := s.acts[id]
		p.Exts = append(p.Exts, PerfExt{ID: id, Calls: s.byExt[id], Active: active[id], ActivationMs: a.Ms, Event: a.Event})
	}
	for id := range active {
		add(id)
	}
	for id := range s.acts {
		add(id)
	}
	for id := range s.byExt {
		add(id)
	}
	s.mu.Unlock()
	sortPerfExts(p.Exts)
	return p
}

func sortPerfExts(l []PerfExt) {
	sort.Slice(l, func(i, j int) bool {
		if l[i].Calls != l[j].Calls {
			return l[i].Calls > l[j].Calls
		}
		return l[i].ID < l[j].ID
	})
}

// Waiting: llamadas nuestras al host que alguien está esperando (un comando largo en marcha).
func (h *Host) Waiting() int {
	h.R.mu.Lock()
	defer h.R.mu.Unlock()
	n := 0
	for _, p := range h.R.pending {
		if p.ch != nil {
			n++
		}
	}
	return n
}

// ---------- CPU y RAM leyendo /proc ----------

// ClkTck: ticks de reloj por segundo de /proc/<pid>/stat (USER_HZ, 100 en Linux).
const ClkTck = 100

// procDir: raíz de /proc (las pruebas usan una carpeta falsa).
var procDir = "/proc"

// ProcInfo: un proceso del árbol del host.
type ProcInfo struct {
	Pid, PPid int
	Ticks     uint64 // utime + stime
	RSSKB     int64
	Comm      string
	Cmd       string // línea de órdenes (cortada)
}

// parseProcStat: /proc/<pid>/stat → nombre, padre y ticks de CPU (utime+stime). El nombre va
// entre paréntesis y puede llevar espacios o paréntesis: se busca el último «)».
func parseProcStat(s string) (comm string, ppid int, ticks uint64, ok bool) {
	i, j := strings.IndexByte(s, '('), strings.LastIndexByte(s, ')')
	if i < 0 || j < i {
		return "", 0, 0, false
	}
	comm = s[i+1 : j]
	f := strings.Fields(s[j+1:])
	// f[0]=estado f[1]=ppid … f[11]=utime f[12]=stime
	if len(f) < 13 {
		return "", 0, 0, false
	}
	pp, err1 := strconv.Atoi(f[1])
	ut, err2 := strconv.ParseUint(f[11], 10, 64)
	st, err3 := strconv.ParseUint(f[12], 10, 64)
	if err1 != nil || err2 != nil || err3 != nil {
		return "", 0, 0, false
	}
	return comm, pp, ut + st, true
}

// parseVmRSS: VmRSS de /proc/<pid>/status, en kB (0 si no está: proceso zombi o hilo del kernel).
func parseVmRSS(status string) int64 {
	for _, l := range strings.Split(status, "\n") {
		if strings.HasPrefix(l, "VmRSS:") {
			f := strings.Fields(l[len("VmRSS:"):])
			if len(f) > 0 {
				n, _ := strconv.ParseInt(f[0], 10, 64)
				return n
			}
		}
	}
	return 0
}

// ProcTree: el proceso root y todos sus descendientes (el sandbox y nice pueden quedar entre el
// IDE y node, y las extensiones lanzan servidores de lenguaje). Lee /proc una vez por muestra.
func ProcTree(root int) []ProcInfo {
	if root <= 0 {
		return nil
	}
	ents, err := os.ReadDir(procDir)
	if err != nil {
		return nil
	}
	type st struct {
		comm  string
		ppid  int
		ticks uint64
	}
	all := map[int]st{}
	kids := map[int][]int{}
	for _, e := range ents {
		pid, err := strconv.Atoi(e.Name())
		if err != nil || pid <= 0 {
			continue
		}
		b, err := os.ReadFile(filepath.Join(procDir, e.Name(), "stat"))
		if err != nil {
			continue
		}
		comm, pp, t, ok := parseProcStat(string(b))
		if !ok {
			continue
		}
		all[pid] = st{comm, pp, t}
		kids[pp] = append(kids[pp], pid)
	}
	if _, ok := all[root]; !ok {
		return nil
	}
	var out []ProcInfo
	queue := []int{root}
	seen := map[int]bool{}
	for len(queue) > 0 && len(out) < 512 {
		pid := queue[0]
		queue = queue[1:]
		if seen[pid] {
			continue
		}
		seen[pid] = true
		s := all[pid]
		p := ProcInfo{Pid: pid, PPid: s.ppid, Ticks: s.ticks, Comm: s.comm}
		dir := filepath.Join(procDir, strconv.Itoa(pid))
		if b, err := os.ReadFile(filepath.Join(dir, "status")); err == nil {
			p.RSSKB = parseVmRSS(string(b))
		}
		if b, err := os.ReadFile(filepath.Join(dir, "cmdline")); err == nil {
			if len(b) > 4096 {
				b = b[:4096]
			}
			p.Cmd = strings.TrimSpace(strings.ReplaceAll(string(b), "\x00", " "))
		}
		out = append(out, p)
		sort.Ints(kids[pid])
		queue = append(queue, kids[pid]...)
	}
	return out
}

// CPUPercent: uso de CPU entre dos muestras (100 = un núcleo entero).
func CPUPercent(prev, cur uint64, dt time.Duration) float64 {
	if dt <= 0 || cur < prev {
		return 0
	}
	return float64(cur-prev) / ClkTck / dt.Seconds() * 100
}

// ProcOwner: extensión dueña de un proceso hijo (su línea de órdenes pasa por la carpeta de la
// extensión, como los servidores de lenguaje que trae dentro); "" si no se sabe.
func ProcOwner(cmd string, exts map[string]string) string {
	best, bestLen := "", 0
	for id, dir := range exts {
		if dir == "" {
			continue
		}
		d := filepath.Clean(dir) + string(filepath.Separator)
		if strings.Contains(cmd, d) && len(d) > bestLen {
			best, bestLen = id, len(d)
		}
	}
	return best
}

// ExtDirs: id (en minúsculas) → carpeta de cada extensión cargada en el host.
func (h *Host) ExtDirs() map[string]string {
	out := map[string]string{}
	for _, e := range h.opt.Exts {
		out[strings.ToLower(e.ID)] = e.Dir
	}
	return out
}
