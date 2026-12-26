package main

// Lo que declaran las extensiones de VS Code en «contributes» y que el IDE aplica leyendo su
// package.json, sin arrancar el host: atajos (keybindings), menús del editor y del explorador,
// fragmentos (snippets), lenguajes, guías (walkthroughs) y tipos de tarea. Además lee el
// .vscode/tasks.json del proyecto (JSONC) para «Ejecutar tarea».
// Las desactivadas no aportan nada y toda ruta que se lee tiene que quedar dentro de su carpeta.

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"sort"
	"strings"
)

type vscKeybinding struct {
	Ext     string          `json:"ext"`
	Key     string          `json:"key"`
	Command string          `json:"command"`
	When    string          `json:"when,omitempty"`
	Args    json.RawMessage `json:"args,omitempty"`
}

type vscMenu struct {
	Ext     string `json:"ext"`
	Menu    string `json:"menu"` // editor/context | explorer/context | editor/title
	Command string `json:"command"`
	Title   string `json:"title"`
	When    string `json:"when,omitempty"`
	Group   string `json:"group,omitempty"`
}

type vscSnippet struct {
	Ext         string `json:"ext"`
	Language    string `json:"language"` // vacío: vale para todos
	Name        string `json:"name"`
	Prefix      string `json:"prefix"`
	Body        string `json:"body"`
	Description string `json:"description,omitempty"`
}

type vscLanguage struct {
	ID         string   `json:"id"`
	Extensions []string `json:"extensions,omitempty"`
	Filenames  []string `json:"filenames,omitempty"`
}

type vscWalkStep struct {
	ID          string `json:"id"`
	Title       string `json:"title"`
	Description string `json:"description,omitempty"`
	Markdown    string `json:"markdown,omitempty"` // contenido de media.markdown (si lo trae)
}

type vscWalkthrough struct {
	Ext         string        `json:"ext"`
	ID          string        `json:"id"`
	Title       string        `json:"title"`
	Description string        `json:"description,omitempty"`
	Steps       []vscWalkStep `json:"steps"`
}

type vscTaskDef struct {
	Ext      string   `json:"ext"`
	Type     string   `json:"type"`
	Required []string `json:"required,omitempty"`
}

// vscContrib: lo de todas las extensiones activadas (lo que la UI necesita para aplicarlo).
type vscContrib struct {
	Keybindings  []vscKeybinding  `json:"keybindings"`
	Menus        []vscMenu        `json:"menus"`
	Snippets     []vscSnippet     `json:"snippets"`
	Languages    []vscLanguage    `json:"languages"`
	Walkthroughs []vscWalkthrough `json:"walkthroughs"`
	TaskDefs     []vscTaskDef     `json:"task_defs"`
}

// Topes: un package.json o un archivo de snippets enorme no debe dejar la UI sin memoria.
const (
	vscFileMax        = 1 << 20
	vscSnippetsPerExt = 2000
	vscMarkdownMax    = 64 << 10
)

// Menús que el IDE sabe mostrar.
var vscMenus = map[string]bool{"editor/context": true, "explorer/context": true, "editor/title": true}

// vscInside: ruta absoluta de rel dentro de dir (enlaces resueltos); false si se sale, no existe,
// es una carpeta o pasa del tope.
func vscInside(dir, rel string) (string, bool) {
	if rel == "" || filepath.IsAbs(rel) {
		return "", false
	}
	root, err := filepath.EvalSymlinks(dir)
	if err != nil {
		return "", false
	}
	abs, err := filepath.EvalSymlinks(filepath.Join(dir, rel))
	if err != nil || !strings.HasPrefix(abs, root+string(filepath.Separator)) {
		return "", false
	}
	st, err := os.Stat(abs)
	if err != nil || st.IsDir() || st.Size() > vscFileMax {
		return "", false
	}
	return abs, true
}

// vscStripJSONC quita comentarios y comas finales (antes de } o ]), siempre fuera de cadenas.
func vscStripJSONC(s string) string {
	// 1) Comentarios.
	var nc strings.Builder
	inStr, esc := false, false
	for i := 0; i < len(s); i++ {
		c := s[i]
		if inStr {
			nc.WriteByte(c)
			if esc {
				esc = false
			} else if c == '\\' {
				esc = true
			} else if c == '"' {
				inStr = false
			}
			continue
		}
		if c == '"' {
			inStr = true
			nc.WriteByte(c)
			continue
		}
		if c == '/' && i+1 < len(s) && s[i+1] == '/' {
			for i < len(s) && s[i] != '\n' {
				i++
			}
			nc.WriteByte('\n')
			continue
		}
		if c == '/' && i+1 < len(s) && s[i+1] == '*' {
			end := strings.Index(s[i+2:], "*/")
			if end < 0 {
				break
			}
			i += end + 3
			continue
		}
		nc.WriteByte(c)
	}
	// 2) Comas finales.
	t := nc.String()
	var out strings.Builder
	inStr, esc = false, false
	for i := 0; i < len(t); i++ {
		c := t[i]
		if inStr {
			out.WriteByte(c)
			if esc {
				esc = false
			} else if c == '\\' {
				esc = true
			} else if c == '"' {
				inStr = false
			}
			continue
		}
		if c == '"' {
			inStr = true
		}
		if c == ',' {
			j := i + 1
			for j < len(t) && (t[j] == ' ' || t[j] == '\t' || t[j] == '\n' || t[j] == '\r') {
				j++
			}
			if j < len(t) && (t[j] == '}' || t[j] == ']') {
				continue
			}
		}
		out.WriteByte(c)
	}
	return out.String()
}

// vscUnmarshalJSONC: JSON normal y, si falla, JSONC.
func vscUnmarshalJSONC(b []byte, v any) error {
	if json.Unmarshal(b, v) == nil {
		return nil
	}
	return json.Unmarshal([]byte(vscStripJSONC(string(b))), v)
}

// vscList: un punto de contribución que puede ser una lista o un solo objeto.
func vscList(raw json.RawMessage) []json.RawMessage {
	var list []json.RawMessage
	if json.Unmarshal(raw, &list) == nil {
		return list
	}
	if len(raw) > 0 && raw[0] == '{' {
		return []json.RawMessage{raw}
	}
	return nil
}

// vscStrings: una cadena o una lista de cadenas (prefix, body y description de los snippets).
func vscStrings(raw json.RawMessage) []string {
	var s string
	if json.Unmarshal(raw, &s) == nil {
		return []string{s}
	}
	var l []string
	if json.Unmarshal(raw, &l) == nil {
		return l
	}
	return nil
}

// vscNLS: textos de package.nls.json para los «%clave%» del package.json.
type vscNLS map[string]string

func vscReadNLS(dir string) vscNLS {
	out := vscNLS{}
	p, ok := vscInside(dir, "package.nls.json")
	if !ok {
		return out
	}
	b, err := os.ReadFile(p)
	if err != nil {
		return out
	}
	var m map[string]json.RawMessage
	if vscUnmarshalJSONC(b, &m) != nil {
		return out
	}
	for k, v := range m {
		var s string
		if json.Unmarshal(v, &s) == nil {
			out[k] = s
			continue
		}
		var o struct {
			Message string `json:"message"`
		}
		if json.Unmarshal(v, &o) == nil && o.Message != "" {
			out[k] = o.Message
		}
	}
	return out
}

// text: un título que puede ser cadena, {"value": …} o «%clave%» de package.nls.json.
func (n vscNLS) text(raw json.RawMessage) string {
	var s string
	if json.Unmarshal(raw, &s) != nil {
		var o struct {
			Value string `json:"value"`
		}
		_ = json.Unmarshal(raw, &o)
		s = o.Value
	}
	return n.str(s)
}

func (n vscNLS) str(s string) string {
	if len(s) > 2 && strings.HasPrefix(s, "%") && strings.HasSuffix(s, "%") {
		if t, ok := n[s[1:len(s)-1]]; ok {
			return t
		}
	}
	return s
}

// vscReadContrib: lo que aporta la extensión de dir (id ya validado por quien llama).
func vscReadContrib(dir, id string) vscContrib {
	var c vscContrib
	pkg, ok := vscInside(dir, "package.json")
	if !ok {
		return c
	}
	b, err := os.ReadFile(pkg)
	if err != nil {
		return c
	}
	var raw struct {
		Contributes map[string]json.RawMessage `json:"contributes"`
	}
	if json.Unmarshal(b, &raw) != nil || raw.Contributes == nil {
		return c
	}
	nls := vscReadNLS(dir)
	cont := raw.Contributes

	// Títulos de los comandos (para los menús).
	titles := map[string]string{}
	for _, r := range vscList(cont["commands"]) {
		var cmd struct {
			Command string          `json:"command"`
			Title   json.RawMessage `json:"title"`
		}
		if json.Unmarshal(r, &cmd) == nil && cmd.Command != "" {
			titles[cmd.Command] = nls.text(cmd.Title)
		}
	}

	for _, r := range vscList(cont["keybindings"]) {
		var k struct {
			Key     string          `json:"key"`
			Linux   string          `json:"linux"`
			Command string          `json:"command"`
			When    string          `json:"when"`
			Args    json.RawMessage `json:"args"`
		}
		if json.Unmarshal(r, &k) != nil || k.Command == "" || strings.HasPrefix(k.Command, "-") {
			continue // «-comando» quita un atajo de otro: aquí no aplica
		}
		key := k.Key
		if k.Linux != "" {
			key = k.Linux
		}
		if key == "" {
			continue
		}
		c.Keybindings = append(c.Keybindings, vscKeybinding{Ext: id, Key: key, Command: k.Command, When: k.When, Args: k.Args})
	}

	var menus map[string]json.RawMessage
	if json.Unmarshal(cont["menus"], &menus) == nil {
		names := make([]string, 0, len(menus))
		for m := range menus {
			if vscMenus[m] {
				names = append(names, m)
			}
		}
		sort.Strings(names)
		for _, m := range names {
			for _, r := range vscList(menus[m]) {
				var it struct {
					Command string `json:"command"`
					When    string `json:"when"`
					Group   string `json:"group"`
				}
				if json.Unmarshal(r, &it) != nil || it.Command == "" {
					continue // submenús: todavía no
				}
				t := titles[it.Command]
				if t == "" || strings.HasPrefix(t, "%") {
					t = it.Command
				}
				c.Menus = append(c.Menus, vscMenu{Ext: id, Menu: m, Command: it.Command, Title: t, When: it.When, Group: it.Group})
			}
		}
	}

	for _, r := range vscList(cont["snippets"]) {
		var s struct {
			Language string `json:"language"`
			Path     string `json:"path"`
		}
		if json.Unmarshal(r, &s) != nil {
			continue
		}
		p, ok := vscInside(dir, s.Path)
		if !ok {
			continue
		}
		for _, sn := range vscReadSnippets(p, s.Language, id) {
			if len(c.Snippets) >= vscSnippetsPerExt {
				break
			}
			c.Snippets = append(c.Snippets, sn)
		}
	}

	for _, r := range vscList(cont["languages"]) {
		var l vscLanguage
		if json.Unmarshal(r, &l) == nil && l.ID != "" && (len(l.Extensions) > 0 || len(l.Filenames) > 0) {
			c.Languages = append(c.Languages, l)
		}
	}

	for _, r := range vscList(cont["walkthroughs"]) {
		var w struct {
			ID          string `json:"id"`
			Title       string `json:"title"`
			Description string `json:"description"`
			Steps       []struct {
				ID          string `json:"id"`
				Title       string `json:"title"`
				Description string `json:"description"`
				Media       struct {
					Markdown string `json:"markdown"`
				} `json:"media"`
			} `json:"steps"`
		}
		if json.Unmarshal(r, &w) != nil || w.Title == "" {
			continue
		}
		wt := vscWalkthrough{Ext: id, ID: w.ID, Title: nls.str(w.Title), Description: nls.str(w.Description)}
		for _, st := range w.Steps {
			step := vscWalkStep{ID: st.ID, Title: nls.str(st.Title), Description: nls.str(st.Description)}
			if st.Media.Markdown != "" {
				if p, ok := vscInside(dir, st.Media.Markdown); ok {
					if b, err := os.ReadFile(p); err == nil && len(b) <= vscMarkdownMax {
						step.Markdown = string(b)
					}
				}
			}
			wt.Steps = append(wt.Steps, step)
		}
		c.Walkthroughs = append(c.Walkthroughs, wt)
	}

	for _, r := range vscList(cont["taskDefinitions"]) {
		var d struct {
			Type     string   `json:"type"`
			Required []string `json:"required"`
		}
		if json.Unmarshal(r, &d) == nil && d.Type != "" {
			c.TaskDefs = append(c.TaskDefs, vscTaskDef{Ext: id, Type: d.Type, Required: d.Required})
		}
	}
	return c
}

// vscReadSnippets: un archivo de snippets (.json o .code-snippets, con comentarios) ya validado.
// language vacío (los .code-snippets globales): cada snippet dice los suyos en «scope».
func vscReadSnippets(path, language, id string) []vscSnippet {
	b, err := os.ReadFile(path)
	if err != nil {
		return nil
	}
	var m map[string]json.RawMessage
	if vscUnmarshalJSONC(b, &m) != nil {
		return nil
	}
	names := make([]string, 0, len(m))
	for k := range m {
		names = append(names, k)
	}
	sort.Strings(names)
	var out []vscSnippet
	for _, name := range names {
		var s struct {
			Prefix      json.RawMessage `json:"prefix"`
			Body        json.RawMessage `json:"body"`
			Description json.RawMessage `json:"description"`
			Scope       string          `json:"scope"`
		}
		if json.Unmarshal(m[name], &s) != nil {
			continue
		}
		body := strings.Join(vscStrings(s.Body), "\n")
		if body == "" {
			continue
		}
		desc := strings.Join(vscStrings(s.Description), "\n")
		langs := []string{language}
		if language == "" && s.Scope != "" {
			langs = nil
			for _, l := range strings.Split(s.Scope, ",") {
				if l = strings.TrimSpace(l); l != "" {
					langs = append(langs, l)
				}
			}
		}
		for _, p := range vscStrings(s.Prefix) {
			if p == "" {
				continue
			}
			for _, l := range langs {
				out = append(out, vscSnippet{Ext: id, Language: l, Name: name, Prefix: p, Body: body, Description: desc})
			}
		}
	}
	return out
}

// vscContribAll: lo de todas las extensiones instaladas y activadas.
func (a *App) vscContribAll() vscContrib {
	var all vscContrib
	exts, _ := a.vsInstalled()
	for _, e := range exts {
		if e.Disabled || !reVSID.MatchString(e.ID) {
			continue
		}
		c := vscReadContrib(e.Dir, e.ID)
		all.Keybindings = append(all.Keybindings, c.Keybindings...)
		all.Menus = append(all.Menus, c.Menus...)
		all.Snippets = append(all.Snippets, c.Snippets...)
		all.Languages = append(all.Languages, c.Languages...)
		all.Walkthroughs = append(all.Walkthroughs, c.Walkthroughs...)
		all.TaskDefs = append(all.TaskDefs, c.TaskDefs...)
	}
	return all
}

// ---------------- tareas (.vscode/tasks.json) ----------------

type vscTask struct {
	Label    string            `json:"label"`
	Type     string            `json:"type"`
	Command  string            `json:"command"`
	Args     []string          `json:"args,omitempty"`
	Cwd      string            `json:"cwd,omitempty"`
	Env      map[string]string `json:"env,omitempty"`
	Detail   string            `json:"detail,omitempty"`
	Group    string            `json:"group,omitempty"`
	Default  bool              `json:"default,omitempty"`
	Runnable bool              `json:"runnable"`
	Reason   string            `json:"reason,omitempty"` // por qué no se puede lanzar aquí
}

type vscTaskOpts struct {
	Cwd string            `json:"cwd"`
	Env map[string]string `json:"env"`
}

// vscTaskRaw: una tarea tal cual viene (command y args pueden ser cadena u objeto {value}).
type vscTaskRaw struct {
	Label    string            `json:"label"`
	TaskName string            `json:"taskName"`
	Type     string            `json:"type"`
	Command  json.RawMessage   `json:"command"`
	Args     []json.RawMessage `json:"args"`
	Options  *vscTaskOpts      `json:"options"`
	Linux    *struct {
		Command json.RawMessage   `json:"command"`
		Args    []json.RawMessage `json:"args"`
		Options *vscTaskOpts      `json:"options"`
	} `json:"linux"`
	Group  json.RawMessage `json:"group"`
	Detail string          `json:"detail"`
	Script string          `json:"script"`
	Path   string          `json:"path"`
}

// vscValue: cadena o {"value": "…"} (las tareas permiten indicar el entrecomillado así).
func vscValue(raw json.RawMessage) string {
	var s string
	if json.Unmarshal(raw, &s) == nil {
		return s
	}
	var o struct {
		Value json.RawMessage `json:"value"`
	}
	if json.Unmarshal(raw, &o) == nil {
		if json.Unmarshal(o.Value, &s) == nil {
			return s
		}
		var l []string
		if json.Unmarshal(o.Value, &l) == nil {
			return strings.Join(l, " ")
		}
	}
	return ""
}

// vscParseTasks: tareas de un tasks.json (JSONC). defs: tipo de tarea → extensión que lo aporta.
func vscParseTasks(b []byte, defs map[string]string) ([]vscTask, error) {
	var f struct {
		Tasks   []vscTaskRaw    `json:"tasks"`
		Options *vscTaskOpts    `json:"options"`
		Type    string          `json:"type"`
		Command json.RawMessage `json:"command"`
	}
	if err := vscUnmarshalJSONC(b, &f); err != nil {
		return nil, errors.New("tasks.json no se puede leer: " + err.Error())
	}
	var out []vscTask
	for _, r := range f.Tasks {
		t := vscTask{Label: r.Label, Type: r.Type, Detail: r.Detail}
		if t.Label == "" {
			t.Label = r.TaskName
		}
		if t.Type == "" {
			t.Type = f.Type // formato 0.1.0: el tipo y la orden van arriba
		}
		if t.Type == "" {
			t.Type = "process"
		}
		cmd, args, opts := r.Command, r.Args, r.Options
		if len(cmd) == 0 && len(f.Command) > 0 {
			cmd = f.Command
		}
		if r.Linux != nil {
			if len(r.Linux.Command) > 0 {
				cmd = r.Linux.Command
			}
			if r.Linux.Args != nil {
				args = r.Linux.Args
			}
			if r.Linux.Options != nil {
				opts = r.Linux.Options
			}
		}
		t.Command = vscValue(cmd)
		for _, a := range args {
			t.Args = append(t.Args, vscValue(a))
		}
		// Opciones de arriba y luego las de la tarea (éstas ganan).
		for _, o := range []*vscTaskOpts{f.Options, opts} {
			if o == nil {
				continue
			}
			if o.Cwd != "" {
				t.Cwd = o.Cwd
			}
			for k, v := range o.Env {
				if t.Env == nil {
					t.Env = map[string]string{}
				}
				t.Env[k] = v
			}
		}
		var g string
		if json.Unmarshal(r.Group, &g) == nil {
			t.Group = g
		} else {
			var grp struct {
				Kind      string `json:"kind"`
				IsDefault any    `json:"isDefault"`
			}
			if json.Unmarshal(r.Group, &grp) == nil {
				t.Group = grp.Kind
				t.Default = grp.IsDefault == true
			}
		}
		switch t.Type {
		case "shell", "process":
			t.Runnable = t.Command != ""
			if !t.Runnable {
				t.Reason = "no tiene orden (command)"
			}
		case "npm":
			// La de npm es sencilla: «npm run <script>» en su carpeta.
			if r.Script != "" {
				t.Command, t.Args, t.Runnable = "npm", []string{"run", r.Script}, true
				if r.Path != "" {
					t.Cwd = filepath.Join("$"+"{workspaceFolder}", r.Path)
				}
				if t.Label == "" {
					t.Label = "npm: " + r.Script
				}
			} else {
				t.Reason = "tarea npm sin script"
			}
		default:
			if ext := defs[t.Type]; ext != "" {
				t.Reason = "el tipo «" + t.Type + "» lo resuelve la extensión " + ext + " en su host"
			} else {
				t.Reason = "tipo de tarea «" + t.Type + "» desconocido"
			}
		}
		if t.Label == "" {
			t.Label = strings.TrimSpace(t.Command + " " + strings.Join(t.Args, " "))
		}
		if t.Label == "" {
			continue
		}
		out = append(out, t)
	}
	return out, nil
}

func (a *App) registerVSContrib() {
	h := a.srv.Handle
	h("contrib.list", func(context.Context, json.RawMessage) (any, error) {
		return a.vscContribAll(), nil
	})
	h("contrib.tasks", func(context.Context, json.RawMessage) (any, error) {
		project := a.projectFolder()
		if project == "" {
			return nil, errors.New("abre una carpeta (sala propia) para ejecutar tareas")
		}
		res := map[string]any{"folder": project, "tasks": []vscTask{}}
		p, ok := vscInside(project, filepath.Join(".vscode", "tasks.json"))
		if !ok {
			res["missing"] = true
			return res, nil
		}
		b, err := os.ReadFile(p)
		if err != nil {
			return nil, err
		}
		defs := map[string]string{}
		for _, d := range a.vscContribAll().TaskDefs {
			defs[d.Type] = d.Ext
		}
		tasks, err := vscParseTasks(b, defs)
		if err != nil {
			return nil, err
		}
		if tasks != nil {
			res["tasks"] = tasks
		}
		return res, nil
	})
}
