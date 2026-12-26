package main

// Fase 10, punto 6: herramientas sueltas (JSON/YAML, JWT, codificaciones, hashes, comparar
// textos, puertos en uso y editor de .env). Corren en el equipo de quien las usa: nunca van al
// anfitrión, así que no necesitan permisos de sala. El .env sólo con un proyecto propio abierto
// (un invitado no ve los .env del anfitrión: el núcleo los bloquea).

import (
	"bufio"
	"bytes"
	"context"
	"crypto/hmac"
	"crypto/md5"
	"crypto/sha1"
	"crypto/sha256"
	"crypto/sha512"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"hash"
	"hash/crc32"
	"html"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"syscall"
	"time"

	"go.yaml.in/yaml/v4"
)

// ---------------- JSON / YAML ----------------

func toolJSON(text, op string) (map[string]any, error) {
	text = strings.TrimSpace(text)
	if text == "" {
		return map[string]any{"out": ""}, nil
	}
	var v any
	if op == "from_yaml" {
		if err := yaml.Unmarshal([]byte(text), &v); err != nil {
			return map[string]any{"error": "YAML no válido: " + err.Error()}, nil
		}
		v = yamlToJSON(v)
		b, err := json.MarshalIndent(v, "", "  ")
		if err != nil {
			return nil, err
		}
		return map[string]any{"out": string(b)}, nil
	}
	dec := json.NewDecoder(strings.NewReader(text))
	dec.UseNumber()
	if err := dec.Decode(&v); err != nil {
		msg := "JSON no válido: " + err.Error()
		var se *json.SyntaxError
		if errors.As(err, &se) {
			line := 1 + strings.Count(text[:min(int(se.Offset), len(text))], "\n")
			msg = fmt.Sprintf("JSON no válido (línea %d): %v", line, se)
		}
		return map[string]any{"error": msg}, nil
	}
	switch op {
	case "minify":
		var buf bytes.Buffer
		if err := json.Compact(&buf, []byte(text)); err != nil {
			return nil, err
		}
		return map[string]any{"out": buf.String()}, nil
	case "to_yaml":
		// Del JSON tal cual (orden de claves y números exactos), no del mapa de Go.
		d2 := json.NewDecoder(strings.NewReader(text))
		d2.UseNumber()
		n, err := jsonYAMLNode(d2)
		if err != nil {
			return map[string]any{"error": "JSON no válido: " + err.Error()}, nil
		}
		b, err := yaml.Marshal(n)
		if err != nil {
			return nil, err
		}
		return map[string]any{"out": string(b)}, nil
	case "sort":
		b, _ := json.MarshalIndent(v, "", "  ") // los mapas de Go salen con las claves ordenadas
		return map[string]any{"out": string(b)}, nil
	default: // format
		var buf bytes.Buffer
		if err := json.Indent(&buf, []byte(text), "", "  "); err != nil {
			return nil, err
		}
		return map[string]any{"out": buf.String()}, nil
	}
}

// yamlToJSON: los mapas de YAML pueden tener claves no-texto; JSON no.
func yamlToJSON(v any) any {
	switch x := v.(type) {
	case map[string]any:
		for k, e := range x {
			x[k] = yamlToJSON(e)
		}
		return x
	case map[any]any:
		m := map[string]any{}
		for k, e := range x {
			m[fmt.Sprint(k)] = yamlToJSON(e)
		}
		return m
	case []any:
		for i := range x {
			x[i] = yamlToJSON(x[i])
		}
	}
	return v
}

// ---------------- JWT ----------------

func b64any(s string) ([]byte, error) {
	s = strings.TrimSpace(s)
	for _, enc := range []*base64.Encoding{base64.RawURLEncoding, base64.URLEncoding, base64.RawStdEncoding, base64.StdEncoding} {
		if b, err := enc.DecodeString(s); err == nil {
			return b, nil
		}
	}
	return nil, errors.New("no es base64")
}

func toolJWT(token, secret string) (map[string]any, error) {
	token = strings.TrimSpace(strings.TrimPrefix(strings.TrimSpace(token), "Bearer "))
	parts := strings.Split(token, ".")
	if len(parts) != 3 {
		return map[string]any{"error": "un JWT tiene tres partes separadas por puntos"}, nil
	}
	out := map[string]any{}
	pretty := func(i int) (map[string]any, error) {
		b, err := b64any(parts[i])
		if err != nil {
			return nil, err
		}
		var m map[string]any
		if err := json.Unmarshal(b, &m); err != nil {
			return nil, err
		}
		p, _ := json.MarshalIndent(m, "", "  ")
		out[[]string{"header", "payload"}[i]] = string(p)
		return m, nil
	}
	h, err := pretty(0)
	if err != nil {
		return map[string]any{"error": "cabecera ilegible: " + err.Error()}, nil
	}
	p, err := pretty(1)
	if err != nil {
		return map[string]any{"error": "contenido ilegible: " + err.Error()}, nil
	}
	alg := fmt.Sprint(h["alg"])
	out["alg"] = alg
	notes := []string{}
	when := func(k, label string) {
		if f, ok := p[k].(float64); ok {
			t := time.Unix(int64(f), 0)
			notes = append(notes, fmt.Sprintf("%s: %s", label, t.Local().Format("02-01-2006 15:04:05")))
			if k == "exp" {
				out["expired"] = time.Now().After(t)
				if time.Now().After(t) {
					notes = append(notes, "CADUCADO hace "+humanDur(time.Since(t)))
				} else {
					notes = append(notes, "caduca en "+humanDur(time.Until(t)))
				}
			}
		}
	}
	when("iat", "emitido")
	when("nbf", "válido desde")
	when("exp", "caduca")
	if strings.EqualFold(alg, "none") {
		notes = append(notes, "alg none: no está firmado, no te fíes de él")
	}
	// La firma sólo se comprueba con HMAC y si se da el secreto (nunca se guarda ni se envía).
	if secret != "" {
		var hf func() hash.Hash
		switch alg {
		case "HS256":
			hf = sha256.New
		case "HS384":
			hf = sha512.New384
		case "HS512":
			hf = sha512.New
		}
		if hf == nil {
			notes = append(notes, "sólo se comprueban firmas HS256/384/512")
		} else {
			m := hmac.New(hf, []byte(secret))
			m.Write([]byte(parts[0] + "." + parts[1]))
			sig, _ := b64any(parts[2])
			ok := hmac.Equal(sig, m.Sum(nil))
			out["valid"] = ok
			if ok {
				notes = append(notes, "firma correcta")
			} else {
				notes = append(notes, "FIRMA INCORRECTA")
			}
		}
	}
	out["notes"] = strings.Join(notes, " · ")
	return out, nil
}

// ---------------- codificaciones y hashes ----------------

func toolCodec(text, op string) (string, error) {
	switch op {
	case "b64enc":
		return base64.StdEncoding.EncodeToString([]byte(text)), nil
	case "b64urlenc":
		return base64.RawURLEncoding.EncodeToString([]byte(text)), nil
	case "b64dec":
		b, err := b64any(text)
		return string(b), err
	case "urlenc":
		return url.QueryEscape(text), nil
	case "urldec":
		return url.QueryUnescape(strings.TrimSpace(text))
	case "hexenc":
		return hex.EncodeToString([]byte(text)), nil
	case "hexdec":
		b, err := hex.DecodeString(strings.Join(strings.Fields(text), ""))
		return string(b), err
	case "htmlenc":
		return html.EscapeString(text), nil
	case "htmldec":
		return html.UnescapeString(text), nil
	}
	return "", errors.New("operación desconocida")
}

func toolHash(text string) map[string]string {
	sum := func(h hash.Hash) string { h.Write([]byte(text)); return hex.EncodeToString(h.Sum(nil)) }
	return map[string]string{
		"md5": sum(md5.New()), "sha1": sum(sha1.New()), "sha256": sum(sha256.New()), "sha512": sum(sha512.New()),
		"crc32": fmt.Sprintf("%08x", crc32.ChecksumIEEE([]byte(text))),
	}
}

// ---------------- comparar textos ----------------

type diffLine struct {
	Kind string `json:"kind"` // " ", "+", "-"
	Text string `json:"text"`
	A    int    `json:"a"` // número de línea a la izquierda (0 = no hay)
	B    int    `json:"b"`
}

const diffMaxLines = 4000

// toolDiff: diferencias por líneas (Myers, O((N+M)·D) en tiempo y memoria razonable).
func toolDiff(a, b string, ignoreSpace bool) (map[string]any, error) {
	al, bl := strings.Split(a, "\n"), strings.Split(b, "\n")
	if len(al) > diffMaxLines || len(bl) > diffMaxLines {
		return nil, fmt.Errorf("demasiado largo (máx. %d líneas por lado)", diffMaxLines)
	}
	norm := func(s string) string {
		if ignoreSpace {
			return strings.Join(strings.Fields(s), " ")
		}
		return strings.TrimRight(s, "\r")
	}
	n, m := len(al), len(bl)
	max := n + m
	off := max + 1
	v := make([]int, 2*max+3)
	var trace [][]int
	for d := 0; d <= max; d++ {
		trace = append(trace, append([]int(nil), v...))
		done := false
		for k := -d; k <= d; k += 2 {
			var x int
			if k == -d || (k != d && v[off+k-1] < v[off+k+1]) {
				x = v[off+k+1]
			} else {
				x = v[off+k-1] + 1
			}
			y := x - k
			for x < n && y < m && norm(al[x]) == norm(bl[y]) {
				x++
				y++
			}
			v[off+k] = x
			if x >= n && y >= m {
				done = true
				break
			}
		}
		if done {
			trace = append(trace, append([]int(nil), v...))
			break
		}
	}
	// Recorrido hacia atrás.
	var rev []diffLine
	x, y := n, m
	for d := len(trace) - 2; d >= 0 && (x > 0 || y > 0); d-- {
		vv := trace[d]
		k := x - y
		var pk int
		if k == -d || (k != d && vv[off+k-1] < vv[off+k+1]) {
			pk = k + 1
		} else {
			pk = k - 1
		}
		px := vv[off+pk]
		py := px - pk
		for x > px && y > py {
			rev = append(rev, diffLine{" ", al[x-1], x, y})
			x--
			y--
		}
		if d > 0 {
			if x == px {
				rev = append(rev, diffLine{"+", bl[y-1], 0, y})
			} else {
				rev = append(rev, diffLine{"-", al[x-1], x, 0})
			}
		}
		x, y = px, py
	}
	for x > 0 && y > 0 {
		rev = append(rev, diffLine{" ", al[x-1], x, y})
		x--
		y--
	}
	out := make([]diffLine, 0, len(rev))
	add, del := 0, 0
	for i := len(rev) - 1; i >= 0; i-- {
		out = append(out, rev[i])
		switch rev[i].Kind {
		case "+":
			add++
		case "-":
			del++
		}
	}
	return map[string]any{"lines": out, "added": add, "removed": del}, nil
}

// ---------------- puertos en uso ----------------

type portRow struct {
	Proto   string `json:"proto"`
	Addr    string `json:"addr"`
	Port    int    `json:"port"`
	PID     int    `json:"pid"`
	Process string `json:"process"`
	Mine    bool   `json:"mine"` // de mi usuario (se puede parar)
	Public  bool   `json:"public"`
}

func procAddr(hexAddr string) (string, int) {
	h, p, _ := strings.Cut(hexAddr, ":")
	port, _ := strconv.ParseInt(p, 16, 32)
	b, _ := hex.DecodeString(h)
	if len(b) == 4 {
		return fmt.Sprintf("%d.%d.%d.%d", b[3], b[2], b[1], b[0]), int(port)
	}
	if len(b) == 16 {
		// /proc guarda la IPv6 en grupos de 4 bytes en orden de la máquina.
		for i := 0; i < 16; i += 4 {
			b[i], b[i+1], b[i+2], b[i+3] = b[i+3], b[i+2], b[i+1], b[i]
		}
		ip := make([]string, 8)
		for i := 0; i < 8; i++ {
			ip[i] = strconv.FormatUint(uint64(b[2*i])<<8|uint64(b[2*i+1]), 16)
		}
		s := strings.Join(ip, ":")
		switch s {
		case "0:0:0:0:0:0:0:0":
			s = "::"
		case "0:0:0:0:0:0:0:1":
			s = "::1"
		}
		return s, int(port)
	}
	return h, int(port)
}

func toolPorts() ([]portRow, error) {
	// inodo del socket → proceso (sólo los que podemos ver: los nuestros siempre).
	owner := map[string]int{}
	procs, _ := os.ReadDir("/proc")
	for _, p := range procs {
		pid, err := strconv.Atoi(p.Name())
		if err != nil {
			continue
		}
		fds, err := os.ReadDir(filepath.Join("/proc", p.Name(), "fd"))
		if err != nil {
			continue
		}
		for _, fd := range fds {
			l, err := os.Readlink(filepath.Join("/proc", p.Name(), "fd", fd.Name()))
			if err == nil && strings.HasPrefix(l, "socket:[") {
				owner[strings.TrimSuffix(strings.TrimPrefix(l, "socket:["), "]")] = pid
			}
		}
	}
	uid := os.Getuid()
	var out []portRow
	for _, src := range []struct{ file, proto string }{{"tcp", "tcp"}, {"tcp6", "tcp"}, {"udp", "udp"}, {"udp6", "udp"}} {
		f, err := os.Open("/proc/net/" + src.file)
		if err != nil {
			continue
		}
		sc := bufio.NewScanner(f)
		sc.Scan()
		for sc.Scan() {
			fs := strings.Fields(sc.Text())
			if len(fs) < 10 {
				continue
			}
			// TCP: sólo los que escuchan (0A). UDP: los ligados a un puerto (estado 07).
			if (src.proto == "tcp" && fs[3] != "0A") || (src.proto == "udp" && fs[3] != "07") {
				continue
			}
			addr, port := procAddr(fs[1])
			r := portRow{Proto: src.proto, Addr: addr, Port: port, Public: addr == "0.0.0.0" || addr == "::"}
			if u, _ := strconv.Atoi(fs[7]); u == uid {
				r.Mine = true
			}
			if pid, ok := owner[fs[9]]; ok {
				r.PID = pid
				if b, err := os.ReadFile(fmt.Sprintf("/proc/%d/comm", pid)); err == nil {
					r.Process = strings.TrimSpace(string(b))
				}
			}
			out = append(out, r)
		}
		f.Close()
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].Port != out[j].Port {
			return out[i].Port < out[j].Port
		}
		return out[i].Proto+out[i].Addr < out[j].Proto+out[j].Addr
	})
	// Sin repetir el mismo puerto/proceso en IPv4 e IPv6.
	ded := out[:0]
	seen := map[string]bool{}
	for _, r := range out {
		k := fmt.Sprintf("%s/%d/%d/%v", r.Proto, r.Port, r.PID, r.Public)
		if !seen[k] {
			seen[k] = true
			ded = append(ded, r)
		}
	}
	return ded, nil
}

// toolKill: SIGTERM a un proceso de mi usuario que escucha en un puerto (nunca a otros, ni al
// propio ColabIDE).
func toolKill(pid int) error {
	if pid <= 1 || pid == os.Getpid() || pid == os.Getppid() {
		return errors.New("ese proceso no se para desde aquí")
	}
	var st syscall.Stat_t
	if err := syscall.Stat(fmt.Sprintf("/proc/%d", pid), &st); err != nil {
		return errors.New("ese proceso ya no existe")
	}
	if int(st.Uid) != os.Getuid() {
		return errors.New("ese proceso es de otro usuario")
	}
	if b, _ := os.ReadFile(fmt.Sprintf("/proc/%d/comm", pid)); strings.HasPrefix(strings.TrimSpace(string(b)), "colabide") {
		return errors.New("es parte de ColabIDE")
	}
	return syscall.Kill(pid, syscall.SIGTERM)
}

// ---------------- editor de .env ----------------

var envFileRe = regexp.MustCompile(`^\.env(\.[A-Za-z0-9_-]{1,40})?$`)
var envLineRe = regexp.MustCompile(`^\s*(export\s+)?([A-Za-z_][A-Za-z0-9_.-]*)\s*=\s*(.*)$`)

type envRow struct {
	Key     string `json:"key"`
	Value   string `json:"value"`
	Secret  bool   `json:"secret"`
	Comment string `json:"comment,omitempty"` // línea que no es clave=valor (se conserva tal cual)
}

func envSecret(k, v string) bool {
	return ctrSecretEnv.MatchString(k) || ctrSecretVal.MatchString(v)
}

func (a *App) envPath(name string) (string, error) {
	if _, ok := a.remoteRoom(); ok {
		return "", errors.New("los .env del anfitrión no se comparten con los invitados")
	}
	dir := a.projectFolder()
	if dir == "" {
		return "", errors.New("abre un proyecto")
	}
	if name == "" {
		name = ".env"
	}
	if !envFileRe.MatchString(name) {
		return "", errors.New("nombre de archivo no válido")
	}
	return filepath.Join(dir, name), nil
}

func envParse(b []byte) []envRow {
	var rows []envRow
	for _, l := range strings.Split(strings.TrimRight(string(b), "\n"), "\n") {
		m := envLineRe.FindStringSubmatch(l)
		if m == nil {
			rows = append(rows, envRow{Comment: l})
			continue
		}
		v := strings.TrimSpace(m[3])
		if len(v) >= 2 && (v[0] == '"' || v[0] == '\'') && v[len(v)-1] == v[0] {
			v = v[1 : len(v)-1]
		}
		rows = append(rows, envRow{Key: m[2], Value: v, Secret: envSecret(m[2], v)})
	}
	return rows
}

func envFormat(rows []envRow) string {
	var b strings.Builder
	for _, r := range rows {
		if r.Key == "" {
			b.WriteString(r.Comment + "\n")
			continue
		}
		v := r.Value
		if strings.ContainsAny(v, " #\"'\t") {
			v = strconv.Quote(v)
		}
		b.WriteString(r.Key + "=" + v + "\n")
	}
	return b.String()
}

// envGitWarning: ¿el .env acabaría en Git?
func envGitWarning(path string) string {
	dir := filepath.Dir(path)
	if exec.Command("git", "-C", dir, "rev-parse", "--is-inside-work-tree").Run() != nil {
		return ""
	}
	if exec.Command("git", "-C", dir, "ls-files", "--error-unmatch", filepath.Base(path)).Run() == nil {
		return filepath.Base(path) + " ESTÁ en Git: cualquiera con el repositorio ve sus secretos. Sácalo (git rm --cached) y añádelo a .gitignore."
	}
	if exec.Command("git", "-C", dir, "check-ignore", "-q", filepath.Base(path)).Run() != nil {
		return filepath.Base(path) + " no está en .gitignore: un «git add .» lo subiría."
	}
	return ""
}

func (a *App) registerTools() {
	h := a.srv.Handle
	h("tool.json", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct{ Text, Op string }
		_ = json.Unmarshal(raw, &p)
		return toolJSON(p.Text, p.Op)
	})
	h("tool.jwt", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct{ Token, Secret string }
		_ = json.Unmarshal(raw, &p)
		return toolJWT(p.Token, p.Secret)
	})
	h("tool.codec", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct{ Text, Op string }
		_ = json.Unmarshal(raw, &p)
		out, err := toolCodec(p.Text, p.Op)
		if err != nil {
			return map[string]any{"error": err.Error()}, nil
		}
		return map[string]any{"out": out, "hashes": toolHash(p.Text)}, nil
	})
	h("tool.diff", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct {
			A, B        string
			IgnoreSpace bool `json:"ignore_space"`
		}
		_ = json.Unmarshal(raw, &p)
		return toolDiff(p.A, p.B, p.IgnoreSpace)
	})
	h("tool.ports", func(context.Context, json.RawMessage) (any, error) { return toolPorts() })
	h("tool.disk.scan", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct{ Roots []string }
		_ = json.Unmarshal(raw, &p)
		return map[string]any{"items": diskScan(p.Roots, 4*time.Second)}, nil
	})
	h("tool.disk.clean", func(ctx context.Context, raw json.RawMessage) (any, error) {
		var p struct{ ID string }
		_ = json.Unmarshal(raw, &p)
		freed, how, err := diskClean(ctx, p.ID)
		return map[string]any{"id": p.ID, "freed": freed, "how": how}, err
	})
	h("tool.kill", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct{ PID int }
		_ = json.Unmarshal(raw, &p)
		return map[string]any{}, toolKill(p.PID)
	})
	h("tool.env.load", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct{ Name string }
		_ = json.Unmarshal(raw, &p)
		path, err := a.envPath(p.Name)
		if err != nil {
			return nil, err
		}
		files := []string{}
		if ents, err := os.ReadDir(filepath.Dir(path)); err == nil {
			for _, e := range ents {
				if !e.IsDir() && envFileRe.MatchString(e.Name()) {
					files = append(files, e.Name())
				}
			}
		}
		b, err := os.ReadFile(path)
		if err != nil && !os.IsNotExist(err) {
			return nil, err
		}
		return map[string]any{"name": filepath.Base(path), "files": files, "rows": envParse(b), "exists": err == nil, "warning": envGitWarning(path)}, nil
	})
	h("tool.env.save", func(_ context.Context, raw json.RawMessage) (any, error) {
		var p struct {
			Name string
			Rows []envRow
		}
		if err := json.Unmarshal(raw, &p); err != nil {
			return nil, err
		}
		path, err := a.envPath(p.Name)
		if err != nil {
			return nil, err
		}
		for _, r := range p.Rows {
			if r.Key != "" && !regexp.MustCompile(`^[A-Za-z_][A-Za-z0-9_.-]*$`).MatchString(r.Key) {
				return nil, fmt.Errorf("clave no válida: %q", r.Key)
			}
			if strings.ContainsAny(r.Value, "\n\r") {
				return nil, fmt.Errorf("%s: el valor no puede tener saltos de línea", r.Key)
			}
		}
		mode := os.FileMode(0o600)
		if st, err := os.Stat(path); err == nil {
			mode = st.Mode().Perm()
		}
		tmp := path + ".colabide.tmp"
		if err := os.WriteFile(tmp, []byte(envFormat(p.Rows)), mode); err != nil {
			return nil, err
		}
		if err := os.Rename(tmp, path); err != nil {
			return nil, err
		}
		return map[string]any{"warning": envGitWarning(path)}, nil
	})
}

// humanDur: "3 días", "5 h 12 min", "40 s".
func humanDur(d time.Duration) string {
	switch {
	case d >= 48*time.Hour:
		return fmt.Sprintf("%d días", int(d.Hours()/24))
	case d >= time.Hour:
		return fmt.Sprintf("%d h %d min", int(d.Hours()), int(d.Minutes())%60)
	case d >= time.Minute:
		return fmt.Sprintf("%d min", int(d.Minutes()))
	}
	return fmt.Sprintf("%d s", int(d.Seconds()))
}

// jsonYAMLNode: árbol YAML desde los elementos del JSON, con las claves en su orden y los
// números como números (no "1" entre comillas), sin perder precisión.
func jsonYAMLNode(dec *json.Decoder) (*yaml.Node, error) {
	tok, err := dec.Token()
	if err != nil {
		return nil, err
	}
	switch t := tok.(type) {
	case json.Delim:
		switch t {
		case '{':
			n := &yaml.Node{Kind: yaml.MappingNode, Tag: "!!map"}
			for dec.More() {
				kt, err := dec.Token()
				if err != nil {
					return nil, err
				}
				k, _ := kt.(string)
				v, err := jsonYAMLNode(dec)
				if err != nil {
					return nil, err
				}
				n.Content = append(n.Content, &yaml.Node{Kind: yaml.ScalarNode, Tag: "!!str", Value: k}, v)
			}
			_, err := dec.Token() // }
			return n, err
		case '[':
			n := &yaml.Node{Kind: yaml.SequenceNode, Tag: "!!seq"}
			for dec.More() {
				v, err := jsonYAMLNode(dec)
				if err != nil {
					return nil, err
				}
				n.Content = append(n.Content, v)
			}
			_, err := dec.Token() // ]
			return n, err
		}
	case json.Number:
		tag := "!!int"
		if strings.ContainsAny(t.String(), ".eE") {
			tag = "!!float"
		}
		return &yaml.Node{Kind: yaml.ScalarNode, Tag: tag, Value: t.String()}, nil
	case string:
		return &yaml.Node{Kind: yaml.ScalarNode, Tag: "!!str", Value: t}, nil
	case bool:
		return &yaml.Node{Kind: yaml.ScalarNode, Tag: "!!bool", Value: fmt.Sprint(t)}, nil
	case nil:
		return &yaml.Node{Kind: yaml.ScalarNode, Tag: "!!null", Value: "null"}, nil
	}
	return nil, fmt.Errorf("elemento inesperado %v", tok)
}
