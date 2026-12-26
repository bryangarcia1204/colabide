package mcp

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"strings"
)

// Caller llama a un método IPC de colabide-go (por el socket o dentro del proceso).
type Caller func(ctx context.Context, method string, params any) (json.RawMessage, error)

const maxRead = 256 << 10

func obj(props string, required ...string) json.RawMessage {
	req, _ := json.Marshal(required)
	if len(required) == 0 {
		req = []byte("[]")
	}
	return json.RawMessage(`{"type":"object","properties":{` + props + `},"required":` + string(req) + `}`)
}

// IDETools: lo que ColabIDE ofrece a un agente (Claude Code, opencode o el chat integrado).
// Trabajan sobre el documento compartido: lo que se edita aquí lo ven al momento los demás de
// la sala, con los permisos del usuario (un invitado sin "write" no edita nada).
func IDETools(call Caller) []ServerTool {
	decode := func(raw json.RawMessage, v any) error {
		if len(raw) == 0 {
			raw = json.RawMessage("{}")
		}
		return json.Unmarshal(raw, v)
	}
	open := func(ctx context.Context, path string) (string, error) {
		raw, err := call(ctx, "doc.open", map[string]string{"path": path})
		if err != nil {
			return "", err
		}
		var r struct {
			Text string `json:"text"`
		}
		err = json.Unmarshal(raw, &r)
		return r.Text, err
	}
	edit := func(ctx context.Context, path string, index, del int, ins string) error {
		_, err := call(ctx, "doc.edit", map[string]any{"path": path, "index": index, "delete": del, "insert": ins})
		return err
	}
	save := func(ctx context.Context, path string) error {
		_, err := call(ctx, "doc.save", map[string]string{"path": path})
		return err
	}
	return []ServerTool{
		{Tool: Tool{Name: "colabide_status", Description: "Estado de ColabIDE: sala abierta (anfitrión o invitado), proyecto y participantes.", InputSchema: obj("")},
			Handler: func(ctx context.Context, _ json.RawMessage) (string, error) {
				raw, err := call(ctx, "status", map[string]any{})
				return string(raw), err
			}},
		{Tool: Tool{Name: "list_files", Description: "Lista los archivos del proyecto de la sala (rutas relativas).",
			InputSchema: obj(`"prefix":{"type":"string","description":"sólo rutas que empiecen así"}`)},
			Handler: func(ctx context.Context, a json.RawMessage) (string, error) {
				var p struct{ Prefix string }
				_ = decode(a, &p)
				raw, err := call(ctx, "doc.files", map[string]any{})
				if err != nil {
					return "", err
				}
				var r struct {
					Files []struct {
						Path string `json:"path"`
						Dir  bool   `json:"dir"`
					} `json:"files"`
				}
				_ = json.Unmarshal(raw, &r)
				var out []string
				for _, f := range r.Files {
					if !f.Dir && strings.HasPrefix(f.Path, p.Prefix) {
						out = append(out, f.Path)
					}
				}
				sort.Strings(out)
				if len(out) > 3000 {
					out = append(out[:3000], fmt.Sprintf("… y %d más (usa prefix)", len(out)-3000))
				}
				return strings.Join(out, "\n"), nil
			}},
		{Tool: Tool{Name: "read_file", Description: "Lee un archivo del proyecto tal como está ahora en el editor compartido (incluye cambios sin guardar de cualquiera).",
			InputSchema: obj(`"path":{"type":"string","description":"ruta relativa al proyecto"}`, "path")},
			Handler: func(ctx context.Context, a json.RawMessage) (string, error) {
				var p struct{ Path string }
				if err := decode(a, &p); err != nil || p.Path == "" {
					return "", errors.New("falta path")
				}
				t, err := open(ctx, p.Path)
				if len(t) > maxRead {
					t = t[:maxRead] + "\n… (cortado a 256 KB)"
				}
				return t, err
			}},
		{Tool: Tool{Name: "edit_file", Description: "Sustituye old_string por new_string en un archivo (old_string debe aparecer una sola vez salvo replace_all). El cambio llega en vivo a todos los de la sala y se guarda en disco.",
			InputSchema: obj(`"path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"},"replace_all":{"type":"boolean"}`, "path", "old_string", "new_string")},
			Handler: func(ctx context.Context, a json.RawMessage) (string, error) {
				var p struct {
					Path       string `json:"path"`
					OldString  string `json:"old_string"`
					NewString  string `json:"new_string"`
					ReplaceAll bool   `json:"replace_all"`
				}
				if err := decode(a, &p); err != nil || p.Path == "" || p.OldString == "" {
					return "", errors.New("faltan path u old_string")
				}
				text, err := open(ctx, p.Path)
				if err != nil {
					return "", err
				}
				n := strings.Count(text, p.OldString)
				switch {
				case n == 0:
					return "", errors.New("old_string no aparece en el archivo (léelo otra vez: puede que alguien lo haya cambiado)")
				case n > 1 && !p.ReplaceAll:
					return "", fmt.Errorf("old_string aparece %d veces: da más contexto o usa replace_all", n)
				}
				// De atrás hacia delante: los offsets anteriores no se mueven.
				var at []int
				for i := 0; ; {
					j := strings.Index(text[i:], p.OldString)
					if j < 0 {
						break
					}
					at = append(at, i+j)
					i += j + len(p.OldString)
				}
				for k := len(at) - 1; k >= 0; k-- {
					if err := edit(ctx, p.Path, at[k], len(p.OldString), p.NewString); err != nil {
						return "", err
					}
				}
				if err := save(ctx, p.Path); err != nil {
					return "", err
				}
				return fmt.Sprintf("hecho: %d cambio(s) en %s", len(at), p.Path), nil
			}},
		{Tool: Tool{Name: "write_file", Description: "Crea un archivo o sustituye todo su contenido (en vivo para la sala y guardado en disco).",
			InputSchema: obj(`"path":{"type":"string"},"content":{"type":"string"}`, "path", "content")},
			Handler: func(ctx context.Context, a json.RawMessage) (string, error) {
				var p struct{ Path, Content string }
				if err := decode(a, &p); err != nil || p.Path == "" {
					return "", errors.New("falta path")
				}
				text, err := open(ctx, p.Path)
				if err != nil {
					if _, cerr := call(ctx, "doc.fs", map[string]string{"action": "create_file", "path": p.Path}); cerr != nil {
						return "", fmt.Errorf("%v; crear: %v", err, cerr)
					}
					if text, err = open(ctx, p.Path); err != nil {
						return "", err
					}
				}
				if text != p.Content {
					if err := edit(ctx, p.Path, 0, len(text), p.Content); err != nil {
						return "", err
					}
				}
				if err := save(ctx, p.Path); err != nil {
					return "", err
				}
				return fmt.Sprintf("escrito %s (%d bytes)", p.Path, len(p.Content)), nil
			}},
		{Tool: Tool{Name: "search", Description: "Busca un texto en todo el proyecto (también en lo no guardado). Devuelve ruta:línea: texto.",
			InputSchema: obj(`"query":{"type":"string"},"case_sensitive":{"type":"boolean"}`, "query")},
			Handler: func(ctx context.Context, a json.RawMessage) (string, error) {
				var p struct {
					Query string `json:"query"`
					Case  bool   `json:"case_sensitive"`
				}
				if err := decode(a, &p); err != nil || p.Query == "" {
					return "", errors.New("falta query")
				}
				raw, err := call(ctx, "doc.search", map[string]any{"query": p.Query, "case": p.Case})
				if err != nil {
					return "", err
				}
				var r struct {
					Results []struct {
						Path string `json:"path"`
						Line int    `json:"line"`
						Text string `json:"text"`
					} `json:"results"`
					Truncated bool `json:"truncated"`
				}
				_ = json.Unmarshal(raw, &r)
				var b strings.Builder
				for _, h := range r.Results {
					fmt.Fprintf(&b, "%s:%d: %s\n", h.Path, h.Line, strings.TrimSpace(h.Text))
				}
				if r.Truncated {
					b.WriteString("… (hay más: afina la búsqueda)\n")
				}
				if b.Len() == 0 {
					return "sin resultados", nil
				}
				return b.String(), nil
			}},
		{Tool: Tool{Name: "diagnostics", Description: "Errores y avisos de los servidores de lenguaje (los del panel Problemas).",
			InputSchema: obj(`"path":{"type":"string","description":"sólo este archivo (opcional)"}`)},
			Handler: func(ctx context.Context, a json.RawMessage) (string, error) {
				var p struct{ Path string }
				_ = decode(a, &p)
				raw, err := call(ctx, "doc.lsp", map[string]any{"method": "all_diagnostics"})
				if err != nil {
					return "", err
				}
				var r struct {
					Diagnostics map[string][]struct {
						Line     int    `json:"line"`
						Severity int    `json:"severity"`
						Message  string `json:"message"`
					} `json:"diagnostics"`
				}
				_ = json.Unmarshal(raw, &r)
				paths := make([]string, 0, len(r.Diagnostics))
				for k := range r.Diagnostics {
					if p.Path == "" || k == p.Path {
						paths = append(paths, k)
					}
				}
				sort.Strings(paths)
				var b strings.Builder
				sev := map[int]string{1: "error", 2: "aviso", 3: "info", 4: "pista"}
				for _, path := range paths {
					for _, d := range r.Diagnostics[path] {
						fmt.Fprintf(&b, "%s:%d: %s: %s\n", path, d.Line+1, sev[d.Severity], d.Message)
					}
				}
				if b.Len() == 0 {
					return "sin problemas", nil
				}
				return b.String(), nil
			}},
		{Tool: Tool{Name: "git_status", Description: "Estado de Git del proyecto (rama, archivos cambiados).", InputSchema: obj("")},
			Handler: func(ctx context.Context, _ json.RawMessage) (string, error) {
				raw, err := call(ctx, "doc.git", map[string]any{"method": "status"})
				return string(raw), err
			}},
		{Tool: Tool{Name: "file_history", Description: "Línea de tiempo de un archivo: versiones locales guardadas y commits.",
			InputSchema: obj(`"path":{"type":"string"}`, "path")},
			Handler: func(ctx context.Context, a json.RawMessage) (string, error) {
				var p struct{ Path string }
				if err := decode(a, &p); err != nil || p.Path == "" {
					return "", errors.New("falta path")
				}
				raw, err := call(ctx, "doc.git", map[string]any{"method": "tl_list", "path": p.Path})
				return string(raw), err
			}},
	}
}

// IDEInstructions: lo que se le dice al agente al conectarse.
const IDEInstructions = "ColabIDE es un editor colaborativo en vivo. Usa read_file/edit_file/write_file de ColabIDE " +
	"en lugar de leer o escribir el disco directamente: así ves lo que otros escriben sin guardar y tus " +
	"cambios les llegan al momento. diagnostics trae los errores del servidor de lenguaje."
