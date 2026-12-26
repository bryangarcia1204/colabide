package main

// Gestión de las IA hasta donde puede un cliente: proveedores y claves, modelos y parámetros,
// uso y límites, historial de conversaciones y qué puede leer la IA (Permisos).
//
// Todo vive en <datos de la instancia>/ia/ (carpeta 0700). El proyecto no usa ningún llavero del
// sistema, así que las claves van aparte en ia/claves.json con permisos 0600; nunca salen enteras
// hacia la UI ni a los registros (sólo «…» y los 4 últimos caracteres).

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"
	"unicode/utf8"

	"github.com/anthropics/anthropic-sdk-go/v2"
	"github.com/anthropics/anthropic-sdk-go/v2/option"

	"colabide/go/ipc"
)

const (
	aiKindAnthropic = "anthropic"
	aiKindOpenAI    = "openai"
	aiKindOllama    = "ollama"
	aiAnthropicURL  = "https://api.anthropic.com"
	aiOpenAIURL     = "https://api.openai.com/v1"
	aiOllamaURL     = "http://localhost:11434"
	aiMaxOut        = 128000 // tope de salida de los modelos actuales de Claude
	aiDefaultOut    = 64000
	aiEnvID         = "env" // la API de Claude con las credenciales del entorno (ANTHROPIC_API_KEY / ant auth login)
)

var aiEfforts = []string{"", "low", "medium", "high", "xhigh", "max"}

type aiProvider struct {
	ID      string `json:"id"`
	Name    string `json:"name"`
	Kind    string `json:"kind"`
	BaseURL string `json:"base_url,omitempty"`
}

// aiPerms: qué puede leer la IA. Se respeta al montar el contexto y las herramientas del chat.
type aiPerms struct {
	File      bool `json:"file"`
	Selection bool `json:"selection"`
	Project   bool `json:"project"`
	Terminal  bool `json:"terminal"`
}

type aiConfig struct {
	Provider    string   `json:"provider,omitempty"`       // proveedor de Anthropic del chat por API; vacío = el primero con clave, o el entorno
	ModelChat   string   `json:"model_chat,omitempty"`     // modelo del chat por API (vacío = claude-opus-5-5)
	ModelOC     string   `json:"model_opencode,omitempty"` // proveedor/modelo para opencode
	Effort      string   `json:"effort,omitempty"`
	MaxTokens   int      `json:"max_tokens,omitempty"`
	Temperature *float64 `json:"temperature,omitempty"`
	Perms       aiPerms  `json:"perms"`
	LimitDay    int64    `json:"limit_day,omitempty"`
	LimitMonth  int64    `json:"limit_month,omitempty"`
	LimitBlock  bool     `json:"limit_block,omitempty"`
}

type aiTokens struct {
	In  int64 `json:"in"`
	Out int64 `json:"out"`
}

type aiMsg struct {
	Role string `json:"role"` // user | assistant
	Text string `json:"text"`
}

type aiConv struct {
	ID       string    `json:"id"`
	Title    string    `json:"title"`
	Created  time.Time `json:"created"`
	Updated  time.Time `json:"updated"`
	Provider string    `json:"provider"`
	Model    string    `json:"model,omitempty"`
	Usage    aiTokens  `json:"usage"`
	Messages []aiMsg   `json:"messages"`
}

type aiRate struct {
	Headers map[string]string
	At      time.Time
}

// aiCtx: lo que la UI ofrece como contexto al mandar un mensaje (se filtra otra vez aquí).
type aiCtx struct {
	File      string `json:"file"`
	FileText  string `json:"file_text"`
	Selection string `json:"selection"`
	Terminal  string `json:"terminal"`
}

type aiModel struct {
	ID     string `json:"id"`
	Name   string `json:"name,omitempty"`
	Detail string `json:"detail,omitempty"`
}

type aiAdmin struct {
	mu      sync.Mutex
	dir     string
	provs   []aiProvider
	keys    map[string]string
	cfg     aiConfig
	days    map[string]aiTokens
	rate    map[string]aiRate
	cur     *aiConv
	buf     strings.Builder
	curFile string
	now     func() time.Time
	client  *http.Client
}

// aiAdm: el de este proceso; sin carpeta (antes de registerAIAdmin) no guarda nada.
var aiAdm = newAIAdmin("")

func aiDefaultConfig() aiConfig {
	// Lo de siempre: el archivo abierto, la selección y el proyecto; la terminal, sólo si se pide.
	return aiConfig{Perms: aiPerms{File: true, Selection: true, Project: true}}
}

func newAIAdmin(dir string) *aiAdmin {
	x := &aiAdmin{dir: dir, keys: map[string]string{}, cfg: aiDefaultConfig(), days: map[string]aiTokens{},
		rate: map[string]aiRate{}, now: time.Now, client: &http.Client{Timeout: 20 * time.Second}}
	if dir != "" {
		x.load()
	}
	return x
}

// ---------------- disco ----------------

func (x *aiAdmin) path(name string) string { return filepath.Join(x.dir, name) }

func (x *aiAdmin) load() {
	var st struct {
		Providers []aiProvider `json:"providers"`
		Config    *aiConfig    `json:"config"`
	}
	if b, err := os.ReadFile(x.path("config.json")); err == nil && json.Unmarshal(b, &st) == nil {
		x.provs = st.Providers
		if st.Config != nil {
			x.cfg = *st.Config
		}
	}
	if b, err := os.ReadFile(x.path("claves.json")); err == nil {
		_ = json.Unmarshal(b, &x.keys)
		if x.keys == nil {
			x.keys = map[string]string{}
		}
	}
	var u struct {
		Days map[string]aiTokens `json:"days"`
	}
	if b, err := os.ReadFile(x.path("uso.json")); err == nil && json.Unmarshal(b, &u) == nil && u.Days != nil {
		x.days = u.Days
	}
}

// aiWritePrivate escribe con permisos 0600 (archivo temporal + rename: nunca a medias).
func aiWritePrivate(path string, v any) error {
	b, err := json.MarshalIndent(v, "", "  ")
	if err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return err
	}
	tmp := path + ".tmp"
	f, err := os.OpenFile(tmp, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0o600)
	if err != nil {
		return err
	}
	_, err = f.Write(append(b, '\n'))
	if cerr := f.Close(); err == nil {
		err = cerr
	}
	if err == nil {
		err = os.Chmod(tmp, 0o600) // por si ya existía con otros permisos
	}
	if err != nil {
		_ = os.Remove(tmp)
		return err
	}
	return os.Rename(tmp, path)
}

func (x *aiAdmin) saveConfigLocked() error {
	if x.dir == "" {
		return nil
	}
	return aiWritePrivate(x.path("config.json"), map[string]any{"providers": x.provs, "config": x.cfg})
}

func (x *aiAdmin) saveKeysLocked() error {
	if x.dir == "" {
		return nil
	}
	return aiWritePrivate(x.path("claves.json"), x.keys)
}

func (x *aiAdmin) saveUsageLocked() {
	if x.dir == "" {
		return
	}
	_ = aiWritePrivate(x.path("uso.json"), map[string]any{"days": x.days})
}

var aiConvID = regexp.MustCompile(`^[0-9]{8}-[0-9]{6}-[0-9a-f]{4}$`)

func (x *aiAdmin) convPath(id string) (string, error) {
	if !aiConvID.MatchString(id) {
		return "", errors.New("conversación desconocida")
	}
	if x.dir == "" {
		return "", errors.New("sin carpeta de datos")
	}
	return filepath.Join(x.dir, "conversaciones", id+".json"), nil
}

func (x *aiAdmin) saveConvLocked(c *aiConv) {
	if c == nil {
		return
	}
	if p, err := x.convPath(c.ID); err == nil {
		_ = aiWritePrivate(p, c)
	}
}

func (x *aiAdmin) readConv(id string) (aiConv, error) {
	var c aiConv
	p, err := x.convPath(id)
	if err != nil {
		return c, err
	}
	b, err := os.ReadFile(p)
	if err != nil {
		return c, errors.New("conversación desconocida")
	}
	err = json.Unmarshal(b, &c)
	return c, err
}

// ---------------- utilidades ----------------

// aiMask: «…» y los 4 últimos caracteres (nada si la clave es tan corta que se vería casi entera).
func aiMask(k string) string {
	if k == "" {
		return ""
	}
	r := []rune(k)
	if len(r) < 8 {
		return "…"
	}
	return "…" + string(r[len(r)-4:])
}

// aiScrub quita la clave de un texto (p. ej. un error que la repita).
func aiScrub(s, key string) string {
	if key != "" && len(key) >= 4 {
		s = strings.ReplaceAll(s, key, aiMask(key))
	}
	return s
}

func aiClip(s string, n int) string {
	if len(s) <= n {
		return s
	}
	s = s[:n]
	for len(s) > 0 && !utf8.ValidString(s) {
		s = s[:len(s)-1]
	}
	return s + "…"
}

// aiTail: los últimos n bytes (para la terminal).
func aiTail(s string, n int) string {
	if len(s) <= n {
		return s
	}
	s = s[len(s)-n:]
	for len(s) > 0 && !utf8.RuneStart(s[0]) {
		s = s[1:]
	}
	return "…" + s
}

func aiRandHex(n int) string {
	b := make([]byte, n)
	_, _ = rand.Read(b)
	return hex.EncodeToString(b)
}

func aiIsLoopback(host string) bool {
	if host == "localhost" {
		return true
	}
	ip := net.ParseIP(host)
	return ip != nil && ip.IsLoopback()
}

// aiCheckURL: URL base válida; una clave sólo viaja cifrada (https) salvo a este mismo equipo.
func aiCheckURL(raw string, withKey bool) (string, error) {
	raw = strings.TrimRight(strings.TrimSpace(raw), "/")
	if raw == "" {
		return "", nil
	}
	u, err := url.Parse(raw)
	if err != nil || (u.Scheme != "http" && u.Scheme != "https") || u.Host == "" {
		return "", errors.New("URL no válida: usa http(s)://servidor[:puerto][/ruta]")
	}
	if u.User != nil {
		return "", errors.New("no pongas usuario ni contraseña en la URL")
	}
	if u.Scheme == "http" && withKey && !aiIsLoopback(u.Hostname()) {
		return "", errors.New("la clave sólo se manda por https (o a localhost): cambia la URL a https://")
	}
	return raw, nil
}

func aiDefaultURL(kind string) string {
	switch kind {
	case aiKindOpenAI:
		return aiOpenAIURL
	case aiKindOllama:
		return aiOllamaURL
	}
	return aiAnthropicURL
}

// aiTempAllowed: si se puede fijar la temperatura. La API de Claude la rechaza con 400 en los
// modelos actuales (claude-opus-5-5 incluido) y en la versión 2026-10-21 en todos: nunca se manda.
func aiTempAllowed(kind string) bool { return kind == aiKindOpenAI || kind == aiKindOllama }

// ---------------- proveedores ----------------

func (x *aiAdmin) findLocked(id string) (int, *aiProvider) {
	for i := range x.provs {
		if x.provs[i].ID == id {
			return i, &x.provs[i]
		}
	}
	return -1, nil
}

func (x *aiAdmin) saveProvider(p aiProvider, key string, clearKey bool) (aiProvider, error) {
	p.Name = strings.TrimSpace(p.Name)
	switch p.Kind {
	case aiKindAnthropic, aiKindOpenAI, aiKindOllama:
	default:
		return p, errors.New("tipo de proveedor desconocido (anthropic, openai u ollama)")
	}
	key = strings.TrimSpace(key)
	if strings.ContainsAny(key, " \t\r\n") || len(key) > 1024 {
		return p, errors.New("la clave no puede llevar espacios ni saltos de línea")
	}
	x.mu.Lock()
	defer x.mu.Unlock()
	_, old := x.findLocked(p.ID)
	if p.ID != "" && old == nil {
		return p, errors.New("proveedor desconocido")
	}
	withKey := key != "" || (!clearKey && p.ID != "" && x.keys[p.ID] != "")
	u, err := aiCheckURL(p.BaseURL, withKey)
	if err != nil {
		return p, err
	}
	p.BaseURL = u
	if p.Name == "" {
		p.Name = map[string]string{aiKindAnthropic: "Anthropic", aiKindOpenAI: "OpenAI compatible", aiKindOllama: "Ollama"}[p.Kind]
	}
	if old == nil {
		p.ID = "p" + aiRandHex(4)
		x.provs = append(x.provs, p)
	} else {
		*old = p
	}
	keysChanged := false
	if clearKey && x.keys[p.ID] != "" {
		delete(x.keys, p.ID)
		keysChanged = true
	} else if key != "" {
		x.keys[p.ID] = key
		keysChanged = true
	}
	if keysChanged {
		if err := x.saveKeysLocked(); err != nil {
			return p, fmt.Errorf("no se pudo guardar la clave: %v", err)
		}
	}
	return p, x.saveConfigLocked()
}

func (x *aiAdmin) removeProvider(id string) error {
	x.mu.Lock()
	defer x.mu.Unlock()
	i, p := x.findLocked(id)
	if p == nil {
		return errors.New("proveedor desconocido")
	}
	x.provs = append(x.provs[:i], x.provs[i+1:]...)
	if _, ok := x.keys[id]; ok {
		delete(x.keys, id)
		_ = x.saveKeysLocked()
	}
	delete(x.rate, id)
	if x.cfg.Provider == id {
		x.cfg.Provider = ""
	}
	return x.saveConfigLocked()
}

// chatCreds: proveedor de Anthropic que usa el chat por API (id, clave, URL base). Sin ninguno
// configurado se usan las credenciales del entorno (ANTHROPIC_API_KEY o ant auth login).
func (x *aiAdmin) chatCreds() (id, key, base string) {
	x.mu.Lock()
	defer x.mu.Unlock()
	pick := func(p aiProvider) (string, string, string) { return p.ID, x.keys[p.ID], p.BaseURL }
	if _, p := x.findLocked(x.cfg.Provider); p != nil && p.Kind == aiKindAnthropic {
		return pick(*p)
	}
	for _, p := range x.provs {
		if p.Kind == aiKindAnthropic && x.keys[p.ID] != "" {
			return pick(p)
		}
	}
	return aiEnvID, "", ""
}

// provName: nombre del proveedor para los avisos («Probar»).
func (x *aiAdmin) provName(id string) string {
	if id == aiEnvID || id == "" {
		return "API de Claude (entorno)"
	}
	x.mu.Lock()
	defer x.mu.Unlock()
	if _, p := x.findLocked(id); p != nil {
		return p.Name
	}
	return id
}

// chatTarget: proveedor compatible con OpenAI u Ollama elegido para el chat «API» (aichat.go);
// con uno de Anthropic (o ninguno) el chat sigue con Claude.
func (x *aiAdmin) chatTarget() (aiProvider, string, bool) {
	x.mu.Lock()
	defer x.mu.Unlock()
	if _, p := x.findLocked(x.cfg.Provider); p != nil && (p.Kind == aiKindOpenAI || p.Kind == aiKindOllama) {
		return *p, x.keys[p.ID], true
	}
	return aiProvider{}, "", false
}

// noteRate apunta las cabeceras de límite de tasa que devuelva el proveedor.
func (x *aiAdmin) noteRate(id string, h http.Header) {
	got := map[string]string{}
	for k, v := range h {
		lk := strings.ToLower(k)
		if strings.HasPrefix(lk, "anthropic-ratelimit-") || strings.HasPrefix(lk, "x-ratelimit-") || lk == "retry-after" {
			got[lk] = strings.Join(v, ", ")
		}
	}
	if len(got) == 0 {
		return
	}
	x.mu.Lock()
	x.rate[id] = aiRate{Headers: got, At: x.now()}
	x.mu.Unlock()
}

// aiClientOptions: clave, URL y captura de cabeceras de límite para el cliente del chat.
func aiClientOptions() []option.RequestOption {
	id, key, base := aiAdm.chatCreds()
	var opts []option.RequestOption
	if key != "" {
		opts = append(opts, option.WithAPIKey(key))
	}
	if base != "" {
		opts = append(opts, option.WithBaseURL(base))
	}
	opts = append(opts, option.WithMiddleware(func(r *http.Request, next option.MiddlewareNext) (*http.Response, error) {
		resp, err := next(r)
		if resp != nil {
			aiAdm.noteRate(id, resp.Header)
		}
		return resp, err
	}))
	return opts
}

// ---------------- modelos ----------------

func aiHTTPError(code int, body []byte, key string) error {
	var e struct {
		Error any `json:"error"`
	}
	msg := strings.TrimSpace(string(body))
	if json.Unmarshal(body, &e) == nil && e.Error != nil {
		switch v := e.Error.(type) {
		case string:
			msg = v
		case map[string]any:
			if m, ok := v["message"].(string); ok {
				msg = m
			}
		}
	}
	hint := ""
	switch code {
	case 401, 403:
		hint = " (¿clave incorrecta o sin permiso?)"
	case 404:
		hint = " (¿URL base correcta?)"
	case 429:
		hint = " (límite de tasa: espera un poco)"
	}
	return fmt.Errorf("HTTP %d%s: %s", code, hint, aiClip(aiScrub(msg, key), 300))
}

func (x *aiAdmin) get(ctx context.Context, id, rawURL string, hdr map[string]string, key string, out any) error {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, rawURL, nil)
	if err != nil {
		return err
	}
	for k, v := range hdr {
		req.Header.Set(k, v)
	}
	resp, err := x.client.Do(req)
	if err != nil {
		return errors.New(aiScrub(err.Error(), key))
	}
	defer resp.Body.Close()
	x.noteRate(id, resp.Header)
	body, _ := io.ReadAll(io.LimitReader(resp.Body, 8<<20))
	if resp.StatusCode != http.StatusOK {
		return aiHTTPError(resp.StatusCode, body, key)
	}
	if err := json.Unmarshal(body, out); err != nil {
		return fmt.Errorf("respuesta no esperada del proveedor: %v", err)
	}
	return nil
}

type aiAnthropicPage struct {
	Data []struct {
		ID             string `json:"id"`
		DisplayName    string `json:"display_name"`
		MaxInputTokens int64  `json:"max_input_tokens"`
		MaxTokens      int64  `json:"max_tokens"`
	} `json:"data"`
	HasMore bool   `json:"has_more"`
	LastID  string `json:"last_id"`
}

func (pg aiAnthropicPage) models() []aiModel {
	var out []aiModel
	for _, m := range pg.Data {
		d := ""
		if m.MaxInputTokens > 0 {
			d = fmt.Sprintf("contexto %s · salida %s", aiHuman(m.MaxInputTokens), aiHuman(m.MaxTokens))
		}
		out = append(out, aiModel{ID: m.ID, Name: m.DisplayName, Detail: d})
	}
	return out
}

func aiHuman(n int64) string {
	switch {
	case n >= 1000000 && n%1000000 == 0:
		return strconv.FormatInt(n/1000000, 10) + "M"
	case n >= 1000:
		return strconv.FormatInt(n/1000, 10) + "K"
	}
	return strconv.FormatInt(n, 10)
}

// listModels: modelos de un proveedor con su endpoint de listado.
func (x *aiAdmin) listModels(ctx context.Context, id string) ([]aiModel, error) {
	if id == aiEnvID {
		// Credenciales del entorno: el SDK sabe usar ANTHROPIC_API_KEY y la sesión de «ant auth login».
		var pg aiAnthropicPage
		client := chatClient()
		err := client.Get(ctx, "v1/models", nil, &pg, option.WithQuery("limit", "1000"))
		if err != nil {
			var apiErr *anthropic.Error
			if errors.As(err, &apiErr) && apiErr.StatusCode == 401 {
				return nil, errors.New("sin credenciales en el entorno: añade un proveedor de Anthropic con su clave, define ANTHROPIC_API_KEY o ejecuta «ant auth login»")
			}
			return nil, err
		}
		return pg.models(), nil
	}
	x.mu.Lock()
	_, pp := x.findLocked(id)
	var p aiProvider
	if pp != nil {
		p = *pp
	}
	key := x.keys[id]
	x.mu.Unlock()
	if pp == nil {
		return nil, errors.New("proveedor desconocido")
	}
	base := p.BaseURL
	if base == "" {
		base = aiDefaultURL(p.Kind)
	}
	switch p.Kind {
	case aiKindAnthropic:
		if key == "" {
			return nil, errors.New("falta la clave de API de este proveedor")
		}
		hdr := map[string]string{"x-api-key": key, "anthropic-version": "2023-06-01"}
		var out []aiModel
		after := ""
		for page := 0; page < 10; page++ {
			q := url.Values{"limit": {"1000"}}
			if after != "" {
				q.Set("after_id", after)
			}
			var pg aiAnthropicPage
			if err := x.get(ctx, id, base+"/v1/models?"+q.Encode(), hdr, key, &pg); err != nil {
				return nil, err
			}
			out = append(out, pg.models()...)
			if !pg.HasMore || pg.LastID == "" {
				break
			}
			after = pg.LastID
		}
		return out, nil
	case aiKindOpenAI:
		hdr := map[string]string{}
		if key != "" {
			hdr["Authorization"] = "Bearer " + key
		}
		var r struct {
			Data []struct {
				ID      string `json:"id"`
				OwnedBy string `json:"owned_by"`
			} `json:"data"`
		}
		if err := x.get(ctx, id, base+"/models", hdr, key, &r); err != nil {
			return nil, err
		}
		var out []aiModel
		for _, m := range r.Data {
			out = append(out, aiModel{ID: m.ID, Detail: m.OwnedBy})
		}
		sort.Slice(out, func(i, j int) bool { return out[i].ID < out[j].ID })
		return out, nil
	default: // ollama
		hdr := map[string]string{}
		if key != "" {
			hdr["Authorization"] = "Bearer " + key
		}
		var r struct {
			Models []struct {
				Name    string `json:"name"`
				Size    int64  `json:"size"`
				Details struct {
					ParameterSize string `json:"parameter_size"`
				} `json:"details"`
			} `json:"models"`
		}
		if err := x.get(ctx, id, base+"/api/tags", hdr, key, &r); err != nil {
			return nil, err
		}
		var out []aiModel
		for _, m := range r.Models {
			d := m.Details.ParameterSize
			if m.Size > 0 {
				d = strings.TrimSpace(d + fmt.Sprintf(" · %d MiB", m.Size>>20))
				d = strings.TrimPrefix(d, "· ")
			}
			out = append(out, aiModel{ID: m.Name, Detail: d})
		}
		return out, nil
	}
}

// ---------------- configuración ----------------

func (x *aiAdmin) saveConfig(c aiConfig) error {
	c.ModelChat = strings.TrimSpace(c.ModelChat)
	c.ModelOC = strings.TrimSpace(c.ModelOC)
	ok := false
	for _, e := range aiEfforts {
		ok = ok || e == c.Effort
	}
	if !ok {
		return errors.New("esfuerzo no válido (low, medium, high, xhigh o max)")
	}
	if c.MaxTokens < 0 || c.MaxTokens > aiMaxOut {
		return fmt.Errorf("máximo de tokens de salida entre 1 y %d (0 = por defecto)", aiMaxOut)
	}
	if c.Temperature != nil && (*c.Temperature < 0 || *c.Temperature > 2) {
		return errors.New("temperatura entre 0 y 2")
	}
	if c.LimitDay < 0 || c.LimitMonth < 0 {
		return errors.New("los topes no pueden ser negativos")
	}
	if strings.ContainsAny(c.ModelChat+c.ModelOC, " \t\r\n") {
		return errors.New("el nombre del modelo no lleva espacios")
	}
	x.mu.Lock()
	defer x.mu.Unlock()
	if c.Provider != "" {
		if _, p := x.findLocked(c.Provider); p == nil {
			c.Provider = ""
		}
	}
	x.cfg = c
	return x.saveConfigLocked()
}

func (x *aiAdmin) config() aiConfig {
	x.mu.Lock()
	defer x.mu.Unlock()
	return x.cfg
}

func (x *aiAdmin) maxTokens() int64 {
	if n := x.config().MaxTokens; n > 0 {
		return int64(n)
	}
	return aiDefaultOut
}

// chatDefaults: modelo y esfuerzo configurados cuando el mensaje no trae los suyos.
func (x *aiAdmin) chatDefaults(provider, model, effort string) (string, string) {
	c := x.config()
	switch provider {
	case "claude-api":
		if model == "" {
			model = c.ModelChat
		}
		if effort == "" {
			effort = c.Effort
		}
	case "opencode":
		if model == "" {
			model = c.ModelOC
		}
	}
	return model, effort
}

// ---------------- permisos y contexto ----------------

// composeText añade al mensaje el contexto que dejan los permisos (la UI ya filtra, pero quien
// manda es esta configuración).
func (x *aiAdmin) composeText(text string, c aiCtx) string {
	x.mu.Lock()
	p := x.cfg.Perms
	x.curFile = ""
	if p.File {
		x.curFile = c.File
	}
	x.mu.Unlock()
	return aiComposeText(text, c, p)
}

func aiComposeText(text string, c aiCtx, p aiPerms) string {
	var b strings.Builder
	if p.File && c.File != "" {
		fmt.Fprintf(&b, "Archivo abierto en el editor: %s\n", c.File)
		// Con el proyecto permitido la IA lo lee con read_file si lo necesita; sin él, va aquí.
		if !p.Project && c.FileText != "" {
			fmt.Fprintf(&b, "Contenido:\n```\n%s\n```\n", aiClip(c.FileText, 60000))
		}
	}
	if p.Selection && strings.TrimSpace(c.Selection) != "" {
		fmt.Fprintf(&b, "Selección:\n```\n%s\n```\n", aiClip(c.Selection, 20000))
	}
	if p.Terminal && strings.TrimSpace(c.Terminal) != "" {
		fmt.Fprintf(&b, "Últimas líneas de la terminal:\n```\n%s\n```\n", aiTail(c.Terminal, 8000))
	}
	if b.Len() == 0 {
		return text
	}
	return "<contexto_ide>\n" + b.String() + "</contexto_ide>\n\n" + text
}

func (x *aiAdmin) perms() (aiPerms, string) {
	x.mu.Lock()
	defer x.mu.Unlock()
	return x.cfg.Perms, x.curFile
}

func aiSamePath(a, b string) bool {
	a, b = filepath.Clean(strings.TrimPrefix(a, "./")), filepath.Clean(strings.TrimPrefix(b, "./"))
	return a == b || strings.HasSuffix(a, "/"+b) || strings.HasSuffix(b, "/"+a)
}

// aiFilterTools: sin permiso de proyecto sólo quedan el estado del IDE y leer/editar el archivo
// abierto (si se permite el archivo); nada de buscar, listar, escribir otros ni servidores MCP.
func aiFilterTools(tools []chatTool, p aiPerms, openFile string) []chatTool {
	if p.Project {
		return tools
	}
	var out []chatTool
	for _, t := range tools {
		switch t.def.Name {
		case "colabide_status":
			out = append(out, t)
		case "read_file", "edit_file":
			if !p.File || openFile == "" {
				continue
			}
			h := t.handler
			t.handler = func(ctx context.Context, args json.RawMessage) (string, error) {
				var a struct {
					Path string `json:"path"`
				}
				_ = json.Unmarshal(args, &a)
				if !aiSamePath(a.Path, openFile) {
					return "", fmt.Errorf("sin permiso: sólo puedes usar el archivo abierto (%s); el usuario no ha dado acceso al proyecto", openFile)
				}
				return h(ctx, args)
			}
			out = append(out, t)
		}
	}
	return out
}

// ---------------- uso y límites ----------------

func (x *aiAdmin) totalsLocked() (today, month aiTokens) {
	now := x.now()
	d, m := now.Format("2006-01-02"), now.Format("2006-01")
	for k, v := range x.days {
		if k == d {
			today = v
		}
		if strings.HasPrefix(k, m) {
			month.In += v.In
			month.Out += v.Out
		}
	}
	return
}

func (x *aiAdmin) addUsage(in, out int64) {
	x.mu.Lock()
	defer x.mu.Unlock()
	now := x.now()
	d := now.Format("2006-01-02")
	t := x.days[d]
	t.In += in
	t.Out += out
	x.days[d] = t
	// Se guarda algo más de un año.
	old := now.AddDate(-1, -1, 0).Format("2006-01-02")
	for k := range x.days {
		if k < old {
			delete(x.days, k)
		}
	}
	x.saveUsageLocked()
	if x.cur != nil {
		x.cur.Usage.In += in
		x.cur.Usage.Out += out
		x.saveConvLocked(x.cur)
	}
}

// limitCheck: error si se pasa un tope y hay que bloquear; si no, el aviso (o vacío).
func (x *aiAdmin) limitCheck() (string, error) {
	x.mu.Lock()
	defer x.mu.Unlock()
	today, month := x.totalsLocked()
	var over, near []string
	check := func(name string, used, limit int64) {
		switch {
		case limit <= 0:
		case used >= limit:
			over = append(over, fmt.Sprintf("tope %s de %d tokens alcanzado (llevas %d)", name, limit, used))
		case used*10 >= limit*8:
			near = append(near, fmt.Sprintf("llevas el %d %% del tope %s", used*100/limit, name))
		}
	}
	check("diario", today.In+today.Out, x.cfg.LimitDay)
	check("mensual", month.In+month.Out, x.cfg.LimitMonth)
	if len(over) > 0 {
		msg := strings.Join(over, "; ")
		if x.cfg.LimitBlock {
			return "", errors.New(msg + ": súbelo o quítalo en Gestionar IA → Uso")
		}
		return msg, nil
	}
	return strings.Join(near, "; "), nil
}

func (x *aiAdmin) usageJSON() map[string]any {
	x.mu.Lock()
	defer x.mu.Unlock()
	today, month := x.totalsLocked()
	var conv aiTokens
	if x.cur != nil {
		conv = x.cur.Usage
	}
	rate := map[string]any{}
	for id, r := range x.rate {
		var lines []string
		for k, v := range r.Headers {
			lines = append(lines, k+": "+v)
		}
		sort.Strings(lines)
		rate[id] = map[string]any{"at": r.At.Format("15:04:05"), "headers": lines}
	}
	return map[string]any{"today": today, "month": month, "conv": conv, "rate": rate}
}

// aiUsage: lo llama el chat con el campo usage de cada respuesta de la API.
func (a *App) aiUsage(in, out int64) {
	aiAdm.addUsage(in, out)
	a.notify("ai_usage", aiAdm.usageJSON())
}

// ---------------- historial ----------------

func (x *aiAdmin) convUser(provider, model, text string) {
	x.mu.Lock()
	defer x.mu.Unlock()
	now := x.now()
	if x.cur == nil {
		title := strings.TrimSpace(strings.SplitN(strings.TrimSpace(text), "\n", 2)[0])
		if r := []rune(title); len(r) > 60 {
			title = string(r[:60]) + "…"
		}
		x.cur = &aiConv{ID: now.Format("20060102-150405") + "-" + aiRandHex(2), Title: title, Created: now}
	}
	if provider == "" {
		provider = "claude-code"
	}
	if _, p := x.findLocked(x.cfg.Provider); provider == "claude-api" && p != nil && p.Kind != aiKindAnthropic {
		provider = p.Kind + " · " + p.Name // el chat «API» va a un proveedor compatible con OpenAI u Ollama
	}
	x.cur.Provider, x.cur.Model, x.cur.Updated = provider, model, now
	x.buf.Reset()
	x.cur.Messages = append(x.cur.Messages, aiMsg{Role: "user", Text: text})
	x.saveConvLocked(x.cur)
}

// tap recoge la respuesta que va llegando a la UI (chat_delta / chat_tool / chat_done) para
// guardarla en el historial, venga del proveedor que venga.
func (x *aiAdmin) tap(method string, v any) {
	if !strings.HasPrefix(method, "chat_") {
		return
	}
	m, ok := v.(map[string]any)
	if !ok {
		return
	}
	x.mu.Lock()
	defer x.mu.Unlock()
	if x.cur == nil {
		return
	}
	switch method {
	case "chat_delta":
		s, _ := m["text"].(string)
		x.buf.WriteString(s)
	case "chat_tool":
		name, _ := m["name"].(string)
		fmt.Fprintf(&x.buf, "\n\n> ⚙ %s\n\n", name)
	case "chat_done":
		text := strings.TrimSpace(x.buf.String())
		x.buf.Reset()
		if e, _ := m["error"].(string); e != "" {
			text = strings.TrimSpace(text + "\n\n⚠ " + e)
		}
		if text != "" {
			x.cur.Messages = append(x.cur.Messages, aiMsg{Role: "assistant", Text: text})
		}
		x.cur.Updated = x.now()
		x.saveConvLocked(x.cur)
	}
}

func (x *aiAdmin) convClose() {
	x.mu.Lock()
	x.cur = nil
	x.buf.Reset()
	x.mu.Unlock()
}

func (x *aiAdmin) convList() []map[string]any {
	if x.dir == "" {
		return []map[string]any{}
	}
	files, _ := filepath.Glob(filepath.Join(x.dir, "conversaciones", "*.json"))
	var convs []aiConv
	for _, f := range files {
		id := strings.TrimSuffix(filepath.Base(f), ".json")
		if c, err := x.readConv(id); err == nil {
			convs = append(convs, c)
		}
	}
	sort.Slice(convs, func(i, j int) bool { return convs[i].Updated.After(convs[j].Updated) })
	out := []map[string]any{}
	for _, c := range convs {
		out = append(out, map[string]any{"id": c.ID, "title": c.Title, "updated": c.Updated.Local().Format("2006-01-02 15:04"),
			"provider": c.Provider, "model": c.Model, "in": c.Usage.In, "out": c.Usage.Out, "n": len(c.Messages)})
	}
	return out
}

func (x *aiAdmin) convRename(id, title string) error {
	title = strings.TrimSpace(strings.ReplaceAll(title, "\n", " "))
	if title == "" {
		return errors.New("el nombre no puede estar vacío")
	}
	if r := []rune(title); len(r) > 120 {
		title = string(r[:120])
	}
	c, err := x.readConv(id)
	if err != nil {
		return err
	}
	c.Title = title
	x.mu.Lock()
	defer x.mu.Unlock()
	if x.cur != nil && x.cur.ID == id {
		x.cur.Title = title
		c = *x.cur
	}
	p, _ := x.convPath(id)
	return aiWritePrivate(p, c)
}

func (x *aiAdmin) convDelete(id string) error {
	p, err := x.convPath(id)
	if err != nil {
		return err
	}
	x.mu.Lock()
	if x.cur != nil && x.cur.ID == id {
		x.cur = nil
		x.buf.Reset()
	}
	x.mu.Unlock()
	if err := os.Remove(p); err != nil && !os.IsNotExist(err) {
		return err
	}
	return nil
}

func aiConvMarkdown(c aiConv) string {
	var b strings.Builder
	fmt.Fprintf(&b, "# %s\n\n", c.Title)
	fmt.Fprintf(&b, "- Fecha: %s\n", c.Created.Local().Format("2006-01-02 15:04"))
	who := c.Provider
	if c.Model != "" {
		who += " · " + c.Model
	}
	fmt.Fprintf(&b, "- Proveedor: %s\n", who)
	fmt.Fprintf(&b, "- Tokens: entrada %d · salida %d\n", c.Usage.In, c.Usage.Out)
	for _, m := range c.Messages {
		role := "Tú"
		if m.Role == "assistant" {
			role = "Asistente"
		}
		fmt.Fprintf(&b, "\n## %s\n\n%s\n", role, strings.TrimSpace(m.Text))
	}
	return b.String()
}

var aiSlugBad = regexp.MustCompile(`[^a-z0-9]+`)

// convExport escribe la conversación en Markdown en dir (sin pisar nada) y devuelve la ruta.
func (x *aiAdmin) convExport(id, dir string) (string, error) {
	c, err := x.readConv(id)
	if err != nil {
		return "", err
	}
	slug := strings.Trim(aiSlugBad.ReplaceAllString(strings.ToLower(c.Title), "-"), "-")
	if len(slug) > 40 {
		slug = strings.Trim(slug[:40], "-")
	}
	if slug == "" {
		slug = c.ID
	}
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return "", err
	}
	md := []byte(aiConvMarkdown(c))
	for i := 1; i < 100; i++ {
		name := "conversacion-" + slug + ".md"
		if i > 1 {
			name = fmt.Sprintf("conversacion-%s-%d.md", slug, i)
		}
		p := filepath.Join(dir, name)
		f, err := os.OpenFile(p, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0o644)
		if os.IsExist(err) {
			continue
		}
		if err != nil {
			return "", err
		}
		_, err = f.Write(md)
		if cerr := f.Close(); err == nil {
			err = cerr
		}
		return p, err
	}
	return "", errors.New("demasiados archivos con ese nombre")
}

// aiHistory: la conversación en el formato de la API (sólo texto, turnos alternos).
func aiHistory(msgs []aiMsg) []anthropic.BetaMessageParam {
	type turn struct {
		role string
		text string
	}
	var ts []turn
	for _, m := range msgs {
		t := strings.TrimSpace(m.Text)
		if t == "" || (m.Role != "user" && m.Role != "assistant") {
			continue
		}
		if len(ts) == 0 && m.Role != "user" {
			continue
		}
		if n := len(ts); n > 0 && ts[n-1].role == m.Role {
			ts[n-1].text += "\n\n" + t
			continue
		}
		ts = append(ts, turn{m.Role, t})
	}
	// Un último mensaje sin respuesta se queda fuera: el siguiente sería otro turno de usuario.
	if n := len(ts); n > 0 && ts[n-1].role == "user" {
		ts = ts[:n-1]
	}
	var out []anthropic.BetaMessageParam
	for _, t := range ts {
		if t.role == "user" {
			out = append(out, anthropic.NewBetaUserMessage(anthropic.NewBetaTextBlock(t.text)))
		} else {
			out = append(out, anthropic.BetaMessageParam{OfAssistant: &anthropic.BetaAssistantMessageParam{
				Content: []anthropic.BetaContentBlockParamUnion{anthropic.NewBetaTextBlock(t.text)}}})
		}
	}
	return out
}

// ---------------- estado para la UI ----------------

func (x *aiAdmin) stateJSON() map[string]any {
	x.mu.Lock()
	provs := []map[string]any{}
	for _, p := range x.provs {
		k := x.keys[p.ID]
		provs = append(provs, map[string]any{"id": p.ID, "name": p.Name, "kind": p.Kind, "base_url": p.BaseURL,
			"key": aiMask(k), "has_key": k != "", "temp_ok": aiTempAllowed(p.Kind)})
	}
	cfg := x.cfg
	x.mu.Unlock()
	chatID, _, _ := x.chatCreds()
	if p, _, ok := x.chatTarget(); ok {
		chatID = p.ID
	}
	return map[string]any{
		"providers":     provs,
		"env_key":       aiMask(os.Getenv("ANTHROPIC_API_KEY")),
		"chat_provider": chatID,
		"config":        cfg,
		"usage":         x.usageJSON(),
		"convs":         x.convList(),
		"default_model": chatModel,
	}
}

// ---------------- IPC ----------------

func (a *App) registerAIAdmin() {
	aiAdm = newAIAdmin(filepath.Join(a.dataDir, "ia"))
	h := a.srv.Handle
	state := func() (any, error) { return aiAdm.stateJSON(), nil }
	h("ai.state", func(context.Context, json.RawMessage) (any, error) { return state() })
	h("ai.provider.save", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[struct {
			aiProvider
			Key      string `json:"key"`
			ClearKey bool   `json:"clear_key"`
		}](raw)
		if err != nil {
			return nil, err
		}
		saved, err := aiAdm.saveProvider(p.aiProvider, p.Key, p.ClearKey)
		if err != nil {
			return nil, err
		}
		st := aiAdm.stateJSON()
		st["saved"] = saved.ID
		return st, nil
	})
	h("ai.provider.remove", func(_ context.Context, raw json.RawMessage) (any, error) {
		p, err := ipc.Decode[struct {
			ID string `json:"id"`
		}](raw)
		if err != nil {
			return nil, err
		}
		if err := aiAdm.removeProvider(p.ID); err != nil {
			return nil, err
		}
		return state()
	})
	models := func(ctx context.Context, raw json.RawMessage) (string, []aiModel, error) {
		p, err := ipc.Decode[struct {
			ID string `json:"id"`
		}](raw)
		if err != nil {
			return "", nil, err
		}
		ctx, cancel := context.WithTimeout(ctx, 30*time.Second)
		defer cancel()
		ms, err := aiAdm.listModels(ctx, p.ID)
		return p.ID, ms, err
	}
	h("ai.models", func(ctx context.Context, raw json.RawMessage) (any, error) {
		id, ms, err := models(ctx, raw)
		if err != nil {
			return nil, err
		}
		if ms == nil {
			ms = []aiModel{}
		}
		return map[string]any{"id": id, "models": ms, "usage": aiAdm.usageJSON()}, nil
	})
	h("ai.provider.test", func(ctx context.Context, raw json.RawMessage) (any, error) {
		start := time.Now()
		id, ms, err := models(ctx, raw)
		name := aiAdm.provName(id)
		if err != nil {
			return map[string]any{"id": id, "ok": false, "msg": "✗ " + name + ": " + err.Error(), "usage": aiAdm.usageJSON()}, nil
		}
		return map[string]any{"id": id, "ok": true, "msg": fmt.Sprintf("✓ %s responde: %d modelos (%d ms)", name, len(ms), time.Since(start).Milliseconds()), "usage": aiAdm.usageJSON()}, nil
	})
	h("ai.config.save", func(_ context.Context, raw json.RawMessage) (any, error) {
		c, err := ipc.Decode[aiConfig](raw)
		if err != nil {
			return nil, err
		}
		if err := aiAdm.saveConfig(c); err != nil {
			return nil, err
		}
		return state()
	})
	convID := func(raw json.RawMessage) (string, string, error) {
		p, err := ipc.Decode[struct {
			ID    string `json:"id"`
			Title string `json:"title"`
		}](raw)
		return p.ID, p.Title, err
	}
	h("ai.conv.open", func(_ context.Context, raw json.RawMessage) (any, error) {
		id, _, err := convID(raw)
		if err != nil {
			return nil, err
		}
		c, err := aiAdm.readConv(id)
		if err != nil {
			return nil, err
		}
		return c, nil
	})
	h("ai.conv.rename", func(_ context.Context, raw json.RawMessage) (any, error) {
		id, title, err := convID(raw)
		if err != nil {
			return nil, err
		}
		if err := aiAdm.convRename(id, title); err != nil {
			return nil, err
		}
		return state()
	})
	h("ai.conv.delete", func(_ context.Context, raw json.RawMessage) (any, error) {
		id, _, err := convID(raw)
		if err != nil {
			return nil, err
		}
		if err := aiAdm.convDelete(id); err != nil {
			return nil, err
		}
		return state()
	})
	h("ai.conv.export", func(_ context.Context, raw json.RawMessage) (any, error) {
		id, _, err := convID(raw)
		if err != nil {
			return nil, err
		}
		dir := a.projectFolder()
		if dir == "" {
			dir, _ = os.UserHomeDir()
		}
		p, err := aiAdm.convExport(id, dir)
		if err != nil {
			return nil, err
		}
		return map[string]any{"path": p}, nil
	})
	// Continuar una conversación guardada en el chat (proveedor API: se le pasa el historial).
	h("ai.conv.resume", func(_ context.Context, raw json.RawMessage) (any, error) {
		id, _, err := convID(raw)
		if err != nil {
			return nil, err
		}
		c, err := aiAdm.readConv(id)
		if err != nil {
			return nil, err
		}
		chat.mu.Lock()
		busy := chat.cancel != nil
		chat.mu.Unlock()
		if busy {
			return nil, errors.New("espera a que termine la respuesta en curso")
		}
		a.ccReset()
		chat.mu.Lock()
		chat.history = aiHistory(c.Messages)
		chat.ocActive = false
		chat.mu.Unlock()
		lmHist.mu.Lock()
		lmHist.msgs = lmFromConv(c.Messages) // por si el chat va a un proveedor compatible con OpenAI u Ollama
		lmHist.mu.Unlock()
		aiAdm.mu.Lock()
		cc := c
		aiAdm.cur = &cc
		aiAdm.buf.Reset()
		aiAdm.mu.Unlock()
		return c, nil
	})
}
