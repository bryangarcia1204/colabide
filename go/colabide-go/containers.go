package main

// Contenedores (Fase 10, al estilo Podman Desktop): la API de Docker por su socket, que Podman
// también entiende, así que no hace falta SDK; y Kubernetes con el kubectl del equipo (-o json).
// La UI sólo pregunta mientras el panel está abierto. Un invitado necesita el permiso
// "containers" y, para entrar en un contenedor, el de terminal (escribe en la del anfitrión).

import (
	"bufio"
	"bytes"
	"context"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"sync"
	"time"

	"colabide/go/ipc"
	"colabide/go/session"
)

type ctrEngine struct {
	Sock    string `json:"sock"`
	Name    string `json:"engine"` // podman | docker
	Version string `json:"version"`
	CLI     string `json:"cli"`
	hc      *http.Client
}

var (
	ctrMu   sync.Mutex
	ctrEng  *ctrEngine
	ctrPrev = map[string][3]float64{} // id → (cpu total, sistema, núcleos) de la medida anterior
)

// Ids, nombres de contenedor/volumen/pod: nada que pueda salirse de la ruta de la API.
var ctrSafe = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9_.:@-]{0,254}$`)

func ctrSockets() []string {
	var out []string
	if s := testEnv("COLABIDE_CONTAINER_SOCK"); s != "" {
		return []string{s}
	}
	if h := os.Getenv("DOCKER_HOST"); strings.HasPrefix(h, "unix://") {
		out = append(out, strings.TrimPrefix(h, "unix://"))
	}
	if r := os.Getenv("XDG_RUNTIME_DIR"); r != "" {
		out = append(out, filepath.Join(r, "podman", "podman.sock"))
	}
	out = append(out, fmt.Sprintf("/run/user/%d/podman/podman.sock", os.Getuid()), "/var/run/docker.sock", "/run/podman/podman.sock")
	return out
}

func ctrClient(sock string) *http.Client {
	return &http.Client{Transport: &http.Transport{
		DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
			return (&net.Dialer{Timeout: 2 * time.Second}).DialContext(ctx, "unix", sock)
		},
		MaxIdleConns: 2,
	}}
}

// ctrFind: el primer socket que responde (se recuerda; se vuelve a buscar si deja de responder).
func ctrFind(ctx context.Context) (*ctrEngine, error) {
	ctrMu.Lock()
	defer ctrMu.Unlock()
	if ctrEng != nil {
		return ctrEng, nil
	}
	seen := map[string]bool{}
	for _, s := range ctrSockets() {
		if seen[s] {
			continue
		}
		seen[s] = true
		if fi, err := os.Stat(s); err != nil || fi.Mode()&os.ModeSocket == 0 {
			continue
		}
		e := &ctrEngine{Sock: s, hc: ctrClient(s)}
		b, code, err := e.do(ctx, "GET", "/version", nil)
		if err != nil || code != 200 {
			continue
		}
		var v struct {
			Version    string
			Components []struct{ Name, Version string }
		}
		_ = json.Unmarshal(b, &v)
		e.Name, e.Version = "docker", v.Version
		for _, c := range v.Components {
			if strings.Contains(strings.ToLower(c.Name), "podman") {
				e.Name, e.Version = "podman", c.Version
			}
		}
		e.CLI = e.Name
		if _, err := exec.LookPath(e.CLI); err != nil {
			e.CLI = map[string]string{"podman": "docker", "docker": "podman"}[e.Name]
		}
		ctrEng = e
		return e, nil
	}
	return nil, errors.New("no encuentro Docker ni Podman: arranca el servicio (systemctl --user start podman.socket)")
}

func ctrForget() {
	ctrMu.Lock()
	ctrEng = nil
	ctrMu.Unlock()
}

func (e *ctrEngine) do(ctx context.Context, method, path string, body io.Reader) ([]byte, int, error) {
	ctx, cancel := context.WithTimeout(ctx, 20*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, method, "http://motor"+path, body)
	if err != nil {
		return nil, 0, err
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	res, err := e.hc.Do(req)
	if err != nil {
		return nil, 0, err
	}
	defer res.Body.Close()
	b, err := io.ReadAll(io.LimitReader(res.Body, 8<<20))
	return b, res.StatusCode, err
}

// call: como do, pero un código de error del motor se convierte en su mensaje.
func ctrCall(ctx context.Context, method, path string) ([]byte, error) {
	e, err := ctrFind(ctx)
	if err != nil {
		return nil, err
	}
	b, code, err := e.do(ctx, method, path, nil)
	if err != nil {
		ctrForget()
		return nil, err
	}
	if code >= 400 {
		var m struct {
			Message string `json:"message"`
		}
		_ = json.Unmarshal(b, &m)
		if m.Message == "" {
			m.Message = strings.TrimSpace(string(b))
		}
		return nil, fmt.Errorf("%s (%d)", m.Message, code)
	}
	return b, nil
}

func ctrID(s string) (string, error) {
	if !ctrSafe.MatchString(s) {
		return "", errors.New("identificador no válido")
	}
	return url.PathEscape(s), nil
}

// ---------------- listas ----------------

type ctrRow struct {
	ID      string `json:"id"`
	Name    string `json:"name"`
	Image   string `json:"image"`
	State   string `json:"state"`
	Status  string `json:"status"`
	Ports   string `json:"ports"`
	Created int64  `json:"created"`
	Pod     string `json:"pod,omitempty"`
	// Project: por qué es del proyecto ("compose", "carpeta", "compartido"); vacío = no lo es.
	// Los invitados sólo ven y manejan éstos.
	Project string `json:"project,omitempty"`
	// Group: la familia del contenedor (proyecto de compose, pod o prefijo común del nombre)
	// para que se vea de dónde es cada uno sin conocerlos. GroupInfo dice de dónde sale.
	Group     string `json:"group,omitempty"`
	GroupInfo string `json:"group_info,omitempty"`
	labels    map[string]string
	binds     []string // carpetas del equipo montadas
	volumes   []string // volúmenes con nombre montados
}

func ctrList(ctx context.Context) ([]ctrRow, error) {
	b, err := ctrCall(ctx, "GET", "/containers/json?all=1")
	if err != nil {
		return nil, err
	}
	var raw []struct {
		ID      string `json:"Id"`
		Names   []string
		Image   string
		State   string
		Status  string
		Created int64
		Ports   []struct {
			IP          string
			PrivatePort int
			PublicPort  int
			Type        string
		}
		Labels map[string]string
		Mounts []struct {
			Type, Name, Source string
		}
	}
	if err := json.Unmarshal(b, &raw); err != nil {
		return nil, err
	}
	out := make([]ctrRow, 0, len(raw))
	for _, c := range raw {
		name := c.ID[:min(12, len(c.ID))]
		if len(c.Names) > 0 {
			name = strings.TrimPrefix(c.Names[0], "/")
		}
		var ports []string
		for _, p := range c.Ports {
			if p.PublicPort > 0 {
				ip := p.IP
				if ip == "" || ip == "0.0.0.0" {
					ip = ""
				} else {
					ip += ":"
				}
				ports = append(ports, fmt.Sprintf("%s%d→%d", ip, p.PublicPort, p.PrivatePort))
			}
		}
		row := ctrRow{ID: c.ID, Name: name, Image: c.Image, State: c.State, Status: c.Status,
			Ports: strings.Join(ports, " "), Created: c.Created, Pod: c.Labels["io.kubernetes.pod.name"], labels: c.Labels}
		for _, m := range c.Mounts {
			switch {
			case m.Type == "bind" && m.Source != "":
				row.binds = append(row.binds, m.Source)
			case m.Type == "volume" && m.Name != "":
				row.volumes = append(row.volumes, m.Name)
			}
		}
		out = append(out, row)
	}
	ctrGroup(out)
	return out, nil
}

// ctrGroup pone la familia de cada contenedor y los ordena: familias por nombre (los sueltos al
// final) y, dentro, primero los que están en marcha.
func ctrGroup(out []ctrRow) {
	home, _ := os.UserHomeDir()
	short := func(p string) string {
		if home != "" && strings.HasPrefix(p, home) {
			return "~" + p[len(home):]
		}
		return p
	}
	var rest []int
	for i := range out {
		l := out[i].labels
		proj := firstNon(l["com.docker.compose.project"], l["io.podman.compose.project"])
		switch {
		case proj != "":
			out[i].Group = proj
			out[i].GroupInfo = "compose"
			if wd := firstNon(l["com.docker.compose.project.working_dir"], l["io.podman.compose.project.working_dir"]); wd != "" {
				out[i].GroupInfo += " · " + short(wd)
			}
		case out[i].Pod != "":
			out[i].Group = out[i].Pod
			out[i].GroupInfo = "pod"
		default:
			rest = append(rest, i)
		}
	}
	// Sin etiquetas: por el prefijo de nombre más largo que compartan al menos dos.
	tokens := func(n string) []string {
		return strings.FieldsFunc(n, func(r rune) bool { return r == '-' || r == '_' || r == '.' })
	}
	for _, i := range rest {
		t := tokens(out[i].Name)
		for k := len(t) - 1; k >= 1; k-- {
			pre := strings.Join(t[:k], "-")
			n := 0
			for _, j := range rest {
				if tj := tokens(out[j].Name); len(tj) > k && strings.Join(tj[:k], "-") == pre {
					n++
				}
			}
			if n >= 2 {
				out[i].Group = pre
				out[i].GroupInfo = "mismo prefijo de nombre"
				break
			}
		}
	}
	sort.SliceStable(out, func(i, j int) bool {
		gi, gj := out[i].Group, out[j].Group
		if gi != gj {
			if gi == "" || gj == "" {
				return gj == ""
			}
			return gi < gj
		}
		ri, rj := out[i].State == "running", out[j].State == "running"
		if ri != rj {
			return ri
		}
		return out[i].Name < out[j].Name
	})
}

func ctrImages(ctx context.Context) (any, error) {
	b, err := ctrCall(ctx, "GET", "/images/json")
	if err != nil {
		return nil, err
	}
	var raw []struct {
		ID       string `json:"Id"`
		RepoTags []string
		Size     int64
		Created  int64
	}
	if err := json.Unmarshal(b, &raw); err != nil {
		return nil, err
	}
	out := []map[string]any{}
	for _, i := range raw {
		tag := "<sin etiqueta>"
		if len(i.RepoTags) > 0 {
			tag = strings.Join(i.RepoTags, ", ")
		}
		out = append(out, map[string]any{"id": strings.TrimPrefix(i.ID, "sha256:"), "tag": tag, "size": i.Size, "created": i.Created})
	}
	sort.Slice(out, func(a, b int) bool { return out[a]["tag"].(string) < out[b]["tag"].(string) })
	return out, nil
}

func ctrVolumes(ctx context.Context) (any, error) {
	b, err := ctrCall(ctx, "GET", "/volumes")
	if err != nil {
		return nil, err
	}
	var raw struct {
		Volumes []struct {
			Name       string
			Driver     string
			Mountpoint string
			CreatedAt  string
		}
	}
	if err := json.Unmarshal(b, &raw); err != nil {
		return nil, err
	}
	out := []map[string]any{}
	for _, v := range raw.Volumes {
		out = append(out, map[string]any{"name": v.Name, "driver": v.Driver, "mount": v.Mountpoint, "created": v.CreatedAt})
	}
	sort.Slice(out, func(a, b int) bool { return out[a]["name"].(string) < out[b]["name"].(string) })
	return out, nil
}

// ---------------- acciones ----------------

type ctrActionArgs struct {
	ID string `json:"id"`
	Op string `json:"op"` // start stop restart pause unpause remove | image_remove | volume_remove
}

func ctrAction(ctx context.Context, p ctrActionArgs) error {
	id, err := ctrID(p.ID)
	if err != nil {
		return err
	}
	var method, path string
	switch p.Op {
	case "start", "restart", "pause", "unpause":
		method, path = "POST", "/containers/"+id+"/"+p.Op
	case "stop":
		method, path = "POST", "/containers/"+id+"/stop?t=10"
	case "remove":
		// Sin forzar: uno en marcha hay que pararlo antes (y los volúmenes se quedan).
		method, path = "DELETE", "/containers/"+id
	case "image_remove":
		method, path = "DELETE", "/images/"+id
	case "volume_remove":
		method, path = "DELETE", "/volumes/"+id
	default:
		return errors.New("acción desconocida: " + p.Op)
	}
	_, err = ctrCall(ctx, method, path)
	return err
}

// ---------------- detalle, registros y consumo ----------------

var ctrSecretEnv = regexp.MustCompile(`(?i)(pass|secret|token|key|credential|auth|url|uri|dsn|conn|private|cert|salt|session|cookie|signature|webhook)`)

// ctrSecretVal: valores con pinta de secreto aunque la variable se llame de otra forma.
var ctrSecretVal = regexp.MustCompile(`://[^/\s]*:[^/\s]*@|-----BEGIN|^(sk|pk|ghp|gho|github_pat|xox[abp]|AKIA|glpat)[-_A-Za-z0-9]{8,}|^ey[A-Za-z0-9_-]{10,}\.`)

// ctrInspect: lo útil del inspect. redact: los valores de las variables de entorno con pinta de
// secreto se ocultan (siempre para invitados; también en la vista, salvo que se pidan).
func ctrInspect(ctx context.Context, idIn string, redact bool) (any, error) {
	id, err := ctrID(idIn)
	if err != nil {
		return nil, err
	}
	b, err := ctrCall(ctx, "GET", "/containers/"+id+"/json")
	if err != nil {
		return nil, err
	}
	var c struct {
		ID      string `json:"Id"`
		Name    string
		Created string
		Path    string
		Args    []string
		State   struct {
			Status     string
			StartedAt  string
			FinishedAt string
			ExitCode   int
			Health     *struct{ Status string }
		}
		Config struct {
			Image      string
			Env        []string
			Cmd        []string
			Entrypoint any
			WorkingDir string
			Labels     map[string]string
		}
		Mounts []struct {
			Type, Name, Source, Destination string
			RW                              bool
		}
		NetworkSettings struct {
			Ports map[string][]struct{ HostIp, HostPort string }
		}
		HostConfig struct {
			RestartPolicy struct{ Name string }
			Memory        int64
			NanoCpus      int64
		}
	}
	if err := json.Unmarshal(b, &c); err != nil {
		return nil, err
	}
	env := []string{}
	for _, kv := range c.Config.Env {
		k, v, _ := strings.Cut(kv, "=")
		if redact && (ctrSecretEnv.MatchString(k) || ctrSecretVal.MatchString(v)) && v != "" {
			v = "••••••"
		}
		env = append(env, k+"="+v)
	}
	mounts := []string{}
	for _, m := range c.Mounts {
		src := m.Source
		if m.Type == "volume" && m.Name != "" {
			src = "volumen " + m.Name
		}
		ro := ""
		if !m.RW {
			ro = " (sólo lectura)"
		}
		mounts = append(mounts, src+" → "+m.Destination+ro)
	}
	ports := []string{}
	for k, binds := range c.NetworkSettings.Ports {
		for _, b := range binds {
			ports = append(ports, b.HostIp+":"+b.HostPort+" → "+k)
		}
	}
	sort.Strings(ports)
	cmd := strings.TrimSpace(c.Path + " " + strings.Join(c.Args, " "))
	health := ""
	if c.State.Health != nil {
		health = c.State.Health.Status
	}
	return map[string]any{
		"id": c.ID, "name": strings.TrimPrefix(c.Name, "/"), "image": c.Config.Image, "created": c.Created,
		"state": c.State.Status, "started": c.State.StartedAt, "finished": c.State.FinishedAt, "exit_code": c.State.ExitCode,
		"health": health, "command": cmd, "workdir": c.Config.WorkingDir, "env": env, "mounts": mounts, "ports": ports,
		"restart": c.HostConfig.RestartPolicy.Name, "memory_limit": c.HostConfig.Memory, "cpus": float64(c.HostConfig.NanoCpus) / 1e9,
	}, nil
}

// ctrDemux: el flujo de registros sin TTY va en tramas [tipo 1|2][000][tamaño u32 BE][datos].
func ctrDemux(b []byte) []byte {
	if len(b) < 8 || (b[0] != 1 && b[0] != 2 && b[0] != 0) || b[1] != 0 || b[2] != 0 || b[3] != 0 {
		return b // con TTY: texto tal cual
	}
	var out bytes.Buffer
	for len(b) >= 8 {
		n := int(binary.BigEndian.Uint32(b[4:8]))
		if n > len(b)-8 {
			n = len(b) - 8
		}
		out.Write(b[8 : 8+n])
		b = b[8+n:]
	}
	return out.Bytes()
}

type ctrLogArgs struct {
	ID    string `json:"id"`
	Tail  int    `json:"tail"`
	Since string `json:"since"` // última marca de tiempo recibida (RFC3339Nano): sólo lo nuevo
}

// ctrLogs: las últimas líneas, o sólo las posteriores a since (la UI pregunta cada 2 s mientras
// mira los registros: sirve igual a un invitado, sin flujos abiertos).
func ctrLogs(ctx context.Context, p ctrLogArgs) (any, error) {
	id, err := ctrID(p.ID)
	if err != nil {
		return nil, err
	}
	if p.Tail <= 0 || p.Tail > 2000 {
		p.Tail = 300
	}
	q := url.Values{"stdout": {"1"}, "stderr": {"1"}, "timestamps": {"1"}}
	var since time.Time
	if p.Since != "" {
		if since, err = time.Parse(time.RFC3339Nano, p.Since); err != nil {
			return nil, errors.New("since no válido")
		}
		q.Set("since", fmt.Sprint(since.Unix()))
	} else {
		q.Set("tail", fmt.Sprint(p.Tail))
	}
	b, err := ctrCall(ctx, "GET", "/containers/"+id+"/logs?"+q.Encode())
	if err != nil {
		return nil, err
	}
	var out strings.Builder
	last := p.Since
	sc := bufio.NewScanner(bytes.NewReader(ctrDemux(b)))
	sc.Buffer(make([]byte, 64<<10), 1<<20)
	for sc.Scan() {
		line := sc.Text()
		ts, text, ok := strings.Cut(line, " ")
		t, err := time.Parse(time.RFC3339Nano, ts)
		if !ok || err != nil {
			out.WriteString(line + "\n")
			continue
		}
		if !since.IsZero() && !t.After(since) {
			continue // ya enviada (since de la API va por segundos)
		}
		last = ts
		out.WriteString(text + "\n")
	}
	return map[string]any{"text": out.String(), "last": last}, nil
}

// ctrStats: CPU (% de un núcleo, como top), memoria, red y procesos. La CPU sale de la
// diferencia con la medida anterior de este mismo contenedor.
func ctrStats(ctx context.Context, idIn string) (any, error) {
	id, err := ctrID(idIn)
	if err != nil {
		return nil, err
	}
	b, err := ctrCall(ctx, "GET", "/containers/"+id+"/stats?stream=false")
	if err != nil {
		return nil, err
	}
	var s struct {
		CPU struct {
			Usage struct {
				Total uint64 `json:"total_usage"`
			} `json:"cpu_usage"`
			System uint64 `json:"system_cpu_usage"`
			Online int    `json:"online_cpus"`
		} `json:"cpu_stats"`
		Mem struct {
			Usage uint64 `json:"usage"`
			Limit uint64 `json:"limit"`
		} `json:"memory_stats"`
		Networks map[string]struct {
			Rx uint64 `json:"rx_bytes"`
			Tx uint64 `json:"tx_bytes"`
		} `json:"networks"`
		Pids struct {
			Current uint64 `json:"current"`
		} `json:"pids_stats"`
	}
	if err := json.Unmarshal(b, &s); err != nil {
		return nil, err
	}
	cpu := -1.0
	ctrMu.Lock()
	prev, ok := ctrPrev[idIn]
	cur := [3]float64{float64(s.CPU.Usage.Total), float64(s.CPU.System), float64(max(1, s.CPU.Online))}
	ctrPrev[idIn] = cur
	ctrMu.Unlock()
	if ok && cur[1] > prev[1] && cur[0] >= prev[0] {
		cpu = (cur[0] - prev[0]) / (cur[1] - prev[1]) * cur[2] * 100
	}
	var rx, tx uint64
	for _, n := range s.Networks {
		rx, tx = rx+n.Rx, tx+n.Tx
	}
	return map[string]any{"cpu": cpu, "mem": s.Mem.Usage, "mem_limit": s.Mem.Limit, "rx": rx, "tx": tx, "pids": s.Pids.Current}, nil
}

// ---------------- Kubernetes (kubectl) ----------------

func kubectlBin() string {
	if k := testEnv("COLABIDE_KUBECTL"); k != "" {
		return k
	}
	return "kubectl"
}

func kubectl(ctx context.Context, args ...string) ([]byte, error) {
	ctx, cancel := context.WithTimeout(ctx, 20*time.Second)
	defer cancel()
	for _, a := range args {
		if strings.HasPrefix(a, "-") && !strings.HasPrefix(a, "--context=") && !strings.HasPrefix(a, "--namespace=") &&
			!strings.HasPrefix(a, "--tail=") && a != "-o" && a != "-A" {
			return nil, errors.New("argumento no permitido")
		}
	}
	cmd := exec.CommandContext(ctx, kubectlBin(), args...)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	out, err := cmd.Output()
	if err != nil {
		if errors.Is(err, exec.ErrNotFound) {
			return nil, errors.New("kubectl no está instalado")
		}
		msg := strings.TrimSpace(stderr.String())
		if msg == "" {
			msg = err.Error()
		}
		return nil, errors.New(msg)
	}
	return out, nil
}

var k8sName = regexp.MustCompile(`^[a-z0-9]([a-z0-9.-]{0,252})$`)

type k8sArgs struct {
	Context   string `json:"context"`
	Namespace string `json:"namespace"`
	Pod       string `json:"pod"`
	Tail      int    `json:"tail"`
}

func (p k8sArgs) ctxArgs() ([]string, error) {
	if p.Context == "" {
		return nil, nil
	}
	if strings.HasPrefix(p.Context, "-") || strings.ContainsAny(p.Context, "\n\x00") {
		return nil, errors.New("contexto no válido")
	}
	return []string{"--context=" + p.Context}, nil
}

func k8sContexts(ctx context.Context) (any, error) {
	if _, err := exec.LookPath(kubectlBin()); err != nil {
		return map[string]any{"installed": false, "contexts": []string{}, "current": ""}, nil
	}
	out, err := kubectl(ctx, "config", "get-contexts", "-o", "name")
	if err != nil {
		return nil, err
	}
	list := []string{}
	for _, l := range strings.Split(strings.TrimSpace(string(out)), "\n") {
		if l = strings.TrimSpace(l); l != "" {
			list = append(list, l)
		}
	}
	cur, _ := kubectl(ctx, "config", "current-context")
	return map[string]any{"installed": true, "contexts": list, "current": strings.TrimSpace(string(cur))}, nil
}

func k8sPods(ctx context.Context, p k8sArgs) (any, error) {
	args, err := p.ctxArgs()
	if err != nil {
		return nil, err
	}
	args = append(args, "get", "pods")
	if p.Namespace == "" {
		args = append(args, "-A")
	} else if k8sName.MatchString(p.Namespace) {
		args = append(args, "--namespace="+p.Namespace)
	} else {
		return nil, errors.New("namespace no válido")
	}
	out, err := kubectl(ctx, append(args, "-o", "json")...)
	if err != nil {
		return nil, err
	}
	var list struct {
		Items []struct {
			Metadata struct {
				Name, Namespace   string
				CreationTimestamp string
			}
			Spec   struct{ NodeName string }
			Status struct {
				Phase             string
				ContainerStatuses []struct {
					Ready        bool
					RestartCount int
				}
			}
		}
	}
	if err := json.Unmarshal(out, &list); err != nil {
		return nil, err
	}
	pods := []map[string]any{}
	for _, it := range list.Items {
		ready, restarts := 0, 0
		for _, c := range it.Status.ContainerStatuses {
			if c.Ready {
				ready++
			}
			restarts += c.RestartCount
		}
		pods = append(pods, map[string]any{"namespace": it.Metadata.Namespace, "name": it.Metadata.Name, "phase": it.Status.Phase,
			"ready": fmt.Sprintf("%d/%d", ready, len(it.Status.ContainerStatuses)), "restarts": restarts,
			"node": it.Spec.NodeName, "created": it.Metadata.CreationTimestamp})
	}
	return pods, nil
}

func k8sPodArgs(p k8sArgs) ([]string, error) {
	args, err := p.ctxArgs()
	if err != nil {
		return nil, err
	}
	if !k8sName.MatchString(p.Namespace) || !k8sName.MatchString(p.Pod) {
		return nil, errors.New("pod o namespace no válido")
	}
	return append(args, "--namespace="+p.Namespace), nil
}

func k8sLogs(ctx context.Context, p k8sArgs) (any, error) {
	args, err := k8sPodArgs(p)
	if err != nil {
		return nil, err
	}
	if p.Tail <= 0 || p.Tail > 2000 {
		p.Tail = 300
	}
	out, err := kubectl(ctx, append(args, "logs", p.Pod, fmt.Sprintf("--tail=%d", p.Tail))...)
	if err != nil {
		return nil, err
	}
	return map[string]any{"text": string(out)}, nil
}

func k8sDelete(ctx context.Context, p k8sArgs) error {
	args, err := k8sPodArgs(p)
	if err != nil {
		return err
	}
	_, err = kubectl(ctx, append(args, "delete", "pod", p.Pod)...)
	return err
}

// ---------------- contenedores del proyecto (lo único que ve un invitado) ----------------

// inside: ¿p está dentro de dir (o es dir)? Con rutas limpias y reales (sin trucos con ..).
func inside(p, dir string) bool {
	if p == "" || dir == "" {
		return false
	}
	if rp, err := filepath.EvalSymlinks(p); err == nil {
		p = rp
	}
	if rd, err := filepath.EvalSymlinks(dir); err == nil {
		dir = rd
	}
	rel, err := filepath.Rel(filepath.Clean(dir), filepath.Clean(p))
	return err == nil && rel != ".." && !strings.HasPrefix(rel, "../") && !filepath.IsAbs(rel)
}

// ctrShareFile: contenedores que el anfitrión compartió a mano, por proyecto. Fuera del
// proyecto a propósito: un invitado con permiso de escritura no puede añadirse ninguno.
func (a *App) ctrShareFile() string { return filepath.Join(a.dataDir, "contenedores-compartidos.json") }

func (a *App) ctrShared(folder string) map[string]bool {
	var all map[string][]string
	if b, err := os.ReadFile(a.ctrShareFile()); err == nil {
		_ = json.Unmarshal(b, &all)
	}
	out := map[string]bool{}
	for _, n := range all[folder] {
		out[n] = true
	}
	return out
}

func (a *App) ctrSetShared(folder, name string, on bool) error {
	if folder == "" {
		return errors.New("no hay proyecto abierto")
	}
	ctrMu.Lock()
	defer ctrMu.Unlock()
	all := map[string][]string{}
	if b, err := os.ReadFile(a.ctrShareFile()); err == nil {
		_ = json.Unmarshal(b, &all)
	}
	list := []string{}
	for _, n := range all[folder] {
		if n != name {
			list = append(list, n)
		}
	}
	if on {
		list = append(list, name)
	}
	sort.Strings(list)
	all[folder] = list
	b, _ := json.MarshalIndent(all, "", "  ")
	return os.WriteFile(a.ctrShareFile(), b, 0o600)
}

// ctrMark: marca qué contenedores son del proyecto y por qué.
func ctrMark(rows []ctrRow, folder string, shared map[string]bool) {
	for i := range rows {
		r := &rows[i]
		r.Project = ""
		if folder == "" {
			continue
		}
		switch {
		case shared[r.Name]:
			r.Project = "compartido"
		case inside(r.labels["com.docker.compose.project.working_dir"], folder) || inside(r.labels["io.podman.compose.project.working_dir"], folder):
			r.Project = "compose"
		default:
			for _, b := range r.binds {
				if inside(b, folder) {
					r.Project = "carpeta"
					break
				}
			}
		}
	}
}

func (a *App) ctrListMarked(ctx context.Context) ([]ctrRow, error) {
	rows, err := ctrList(ctx)
	if err != nil {
		return nil, err
	}
	folder := a.projectFolder()
	ctrMark(rows, folder, a.ctrShared(folder))
	return rows, nil
}

// ctrGuestRows: los del proyecto (lo que un invitado puede ver).
func (a *App) ctrGuestRows(ctx context.Context) ([]ctrRow, error) {
	rows, err := a.ctrListMarked(ctx)
	if err != nil {
		return nil, err
	}
	out := []ctrRow{}
	for _, r := range rows {
		if r.Project != "" {
			out = append(out, r)
		}
	}
	return out, nil
}

// ctrGuestAllowed: ¿es id (id completo, prefijo de 12+ o nombre) un contenedor del proyecto?
// Devuelve el id completo de la fila: es lo que va al motor (nunca lo que escribió el invitado,
// que el motor podría resolver por nombre a otro contenedor).
func (a *App) ctrGuestAllowed(ctx context.Context, id string) (string, error) {
	rows, err := a.ctrGuestRows(ctx)
	if err != nil {
		return "", err
	}
	for _, r := range rows {
		if id == r.Name || id == r.ID || (len(id) >= 12 && strings.HasPrefix(r.ID, id)) {
			return r.ID, nil
		}
	}
	return "", errors.New("ese contenedor no es de este proyecto: el anfitrión no lo ha compartido")
}

// ---------------- IPC ----------------

func (a *App) ctrLocal(ctx context.Context, method string, raw json.RawMessage, guest bool) (any, error) {
	switch method {
	case "ctr.info":
		e, err := ctrFind(ctx)
		if err != nil {
			return map[string]any{"engine": "", "error": err.Error()}, nil
		}
		return e, nil
	case "ctr.list":
		return a.ctrListMarked(ctx)
	case "ctr.share":
		if guest {
			return nil, errors.New("sólo el anfitrión decide qué contenedores comparte")
		}
		var p struct {
			Name string `json:"name"`
			On   bool   `json:"on"`
		}
		_ = json.Unmarshal(raw, &p)
		if !ctrSafe.MatchString(p.Name) {
			return nil, errors.New("nombre no válido")
		}
		return map[string]any{}, a.ctrSetShared(a.projectFolder(), p.Name, p.On)
	case "ctr.images":
		return ctrImages(ctx)
	case "ctr.volumes":
		return ctrVolumes(ctx)
	case "ctr.action":
		p, err := ipc.Decode[ctrActionArgs](raw)
		if err != nil {
			return nil, err
		}
		return map[string]any{}, ctrAction(ctx, p)
	case "ctr.inspect":
		var p struct {
			ID     string `json:"id"`
			Reveal bool   `json:"reveal"`
		}
		_ = json.Unmarshal(raw, &p)
		return ctrInspect(ctx, p.ID, guest || !p.Reveal)
	case "ctr.logs":
		p, err := ipc.Decode[ctrLogArgs](raw)
		if err != nil {
			return nil, err
		}
		out, err := ctrLogs(ctx, p)
		if guest && err == nil {
			out = redactAny(out)
		}
		return out, err
	case "ctr.stats":
		var p struct {
			ID string `json:"id"`
		}
		_ = json.Unmarshal(raw, &p)
		return ctrStats(ctx, p.ID)
	case "k8s.contexts":
		return k8sContexts(ctx)
	case "k8s.pods", "k8s.logs", "k8s.delete":
		p, err := ipc.Decode[k8sArgs](raw)
		if err != nil {
			return nil, err
		}
		switch method {
		case "k8s.pods":
			return k8sPods(ctx, p)
		case "k8s.logs":
			out, err := k8sLogs(ctx, p)
			if guest && err == nil {
				out = redactAny(out)
			}
			return out, err
		}
		return map[string]any{}, k8sDelete(ctx, p)
	}
	return nil, errors.New("método desconocido: " + method)
}

var ctrMethods = []string{"ctr.info", "ctr.list", "ctr.share", "ctr.images", "ctr.volumes", "ctr.action", "ctr.inspect", "ctr.logs", "ctr.stats",
	"k8s.contexts", "k8s.pods", "k8s.logs", "k8s.delete"}

func (a *App) registerContainers() {
	for _, m := range ctrMethods {
		m := m
		a.srv.Handle(m, func(ctx context.Context, raw json.RawMessage) (any, error) {
			// Invitado: los contenedores son los del anfitrión.
			if j, ok := a.remoteRoom(); ok {
				out, err := a.askHost(j, m, raw)
				return json.RawMessage(out), err
			}
			return a.ctrLocal(ctx, m, raw, false)
		})
	}
}

// ctrGuest: un invitado (por /room/app) con el permiso containers. Sólo ve y maneja los
// contenedores del proyecto (compose de la carpeta, carpeta montada o compartidos por el
// anfitrión), sus imágenes y volúmenes; arrancar/parar sí, borrar nada; Kubernetes no.
// Acciones auditadas; en el detalle, los secretos del entorno van tapados.
func (a *App) ctrGuest(g session.Guest, method string, params json.RawMessage) (any, error) {
	if g.Perms&session.PermContainers == 0 {
		return nil, errors.New("el anfitrión no te ha dado el permiso containers")
	}
	ctx := context.Background()
	if strings.HasPrefix(method, "k8s.") {
		if method == "k8s.contexts" {
			return map[string]any{"installed": false, "contexts": []string{}, "current": "", "guest": true}, nil
		}
		return nil, errors.New("Kubernetes no se comparte con los invitados")
	}
	switch method {
	case "ctr.info":
		return a.ctrLocal(ctx, method, params, true)
	case "ctr.list":
		return a.ctrGuestRows(ctx)
	case "ctr.images", "ctr.volumes":
		rows, err := a.ctrGuestRows(ctx)
		if err != nil {
			return nil, err
		}
		want := map[string]bool{}
		for _, r := range rows {
			if method == "ctr.images" {
				want[r.Image] = true
			}
			for _, v := range r.volumes {
				want[v] = true
			}
		}
		all, err := a.ctrLocal(ctx, method, params, true)
		if err != nil {
			return nil, err
		}
		out := []map[string]any{}
		for _, it := range all.([]map[string]any) {
			key := fmt.Sprint(it["name"])
			if method == "ctr.images" {
				key = ""
				for _, t := range strings.Split(fmt.Sprint(it["tag"]), ", ") {
					if want[t] || want[strings.TrimPrefix(t, "docker.io/library/")] {
						key = t
					}
				}
			}
			if key != "" && want[key] {
				out = append(out, it)
			}
		}
		return out, nil
	case "ctr.inspect", "ctr.logs", "ctr.stats", "ctr.action":
		var p struct {
			ID string `json:"id"`
			Op string `json:"op"`
		}
		_ = json.Unmarshal(params, &p)
		if method == "ctr.action" && !map[string]bool{"start": true, "stop": true, "restart": true, "pause": true, "unpause": true}[p.Op] {
			return nil, errors.New("un invitado puede arrancar, parar, reiniciar o pausar, pero no borrar")
		}
		full, err := a.ctrGuestAllowed(ctx, p.ID)
		if err != nil {
			return nil, err
		}
		var m map[string]any
		_ = json.Unmarshal(params, &m)
		m["id"] = full
		params, _ = json.Marshal(m)
		if method == "ctr.action" {
			a.audit.Record("containers", map[string]any{"guest": g.Fingerprint, "id": p.ID, "op": p.Op})
		}
		return a.ctrLocal(ctx, method, params, true)
	}
	return nil, errors.New("no disponible para invitados: " + method)
}

// Secretos que suelen salir en los registros de un contenedor: a un invitado le llegan tapados.
var logSecretPatterns = []*regexp.Regexp{
	regexp.MustCompile(`(?i)((?:password|passwd|pwd|secret|token|api[_-]?key|access[_-]?key|private[_-]?key|auth|credential)s?["']?\s*[:=]\s*["']?)[^\s"',;&]+`),
	regexp.MustCompile(`(?i)(bearer\s+)[a-z0-9._~+/=-]{8,}`),
	regexp.MustCompile(`(?i)(basic\s+)[a-z0-9+/=]{8,}`),
	regexp.MustCompile(`()\bAKIA[0-9A-Z]{16}\b`),
	regexp.MustCompile(`()\beyJ[a-zA-Z0-9_-]{8,}\.[a-zA-Z0-9_-]{8,}\.[a-zA-Z0-9_-]{8,}`),
	regexp.MustCompile(`()\b(?:gh[pousr]|github_pat|glpat|xox[abpr]|sk-(?:ant-|proj-)?)[A-Za-z0-9_-]{10,}`),
	regexp.MustCompile(`(://[^:/\s]+:)[^@/\s]+(@)`),
	regexp.MustCompile(`(?s)(-----BEGIN [A-Z ]*PRIVATE KEY-----).*?(-----END [A-Z ]*PRIVATE KEY-----)`),
}

func redactText(s string) string {
	for i, re := range logSecretPatterns {
		switch i {
		case 6, 7:
			s = re.ReplaceAllString(s, "${1}«oculto»${2}")
		default:
			s = re.ReplaceAllString(s, "${1}«oculto»")
		}
	}
	return s
}

// redactAny tapa secretos en cualquier texto de una respuesta (strings dentro de mapas/listas).
func redactAny(v any) any {
	b, err := json.Marshal(v)
	if err != nil {
		return v
	}
	var x any
	if json.Unmarshal(b, &x) != nil {
		return v
	}
	var walk func(any) any
	walk = func(n any) any {
		switch t := n.(type) {
		case string:
			return redactText(t)
		case []any:
			for i := range t {
				t[i] = walk(t[i])
			}
		case map[string]any:
			for k := range t {
				t[k] = walk(t[k])
			}
		}
		return n
	}
	return walk(x)
}
