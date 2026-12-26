package main

// Espacio en disco: dónde dejan los lenguajes y herramientas lo que compilan y descargan
// (target/, node_modules, cachés de npm/pip/go/cargo/gradle/composer…), cuánto ocupa, quién lo
// crea, para qué sirve tenerlo y qué pasa si se borra. Se limpia sólo lo que el escaneo
// encontró, con el comando oficial cuando lo hay, y siempre tras confirmar en la UI.

import (
	"context"
	"errors"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
	"sync"
	"time"
)

type diskItem struct {
	ID       string   `json:"id"`
	Name     string   `json:"name"`
	Kind     string   `json:"kind"` // proyecto | global
	Project  string   `json:"project"`
	Path     string   `json:"path"`
	Bytes    int64    `json:"bytes"`
	Whole    bool     `json:"whole"`
	LastUsed int64    `json:"last_used"`
	Who      string   `json:"who"`
	Benefit  string   `json:"benefit"`
	Risk     string   `json:"risk"`
	Safe     bool     `json:"safe"`
	How      string   `json:"how"`
	Paths    []string `json:"paths"` // todas las carpetas de esta entrada
	cmd      []string // comando oficial (si su programa está instalado)
	dir      string   // dónde ejecutarlo
}

type diskCand struct {
	name, who, benefit, risk string
	safe                     bool
	cmd                      []string
	paths                    []string
}

func userDirs() (home, cache, config, local string) {
	home, _ = os.UserHomeDir()
	cache, _ = os.UserCacheDir()
	config, _ = os.UserConfigDir()
	local = os.Getenv("LOCALAPPDATA")
	return
}

func envOr(k, def string) string {
	if v := os.Getenv(k); v != "" {
		return v
	}
	return def
}

// Cachés de todo el equipo (compartidas por todos tus proyectos).
func globalCands() []diskCand {
	home, cache, config, local := userDirs()
	j := filepath.Join
	cargo := envOr("CARGO_HOME", j(home, ".cargo"))
	rustup := envOr("RUSTUP_HOME", j(home, ".rustup"))
	gopath := envOr("GOPATH", j(home, "go"))
	win := runtime.GOOS == "windows"
	mac := runtime.GOOS == "darwin"
	pick := func(unix, macp, winp string) string {
		switch {
		case win:
			return winp
		case mac:
			return macp
		}
		return unix
	}
	c := []diskCand{
		{"Rust · dependencias descargadas (cargo registry)", "cargo, al compilar cualquier proyecto Rust (también cuando lo lanza rust-analyzer)",
			"Compilar sin volver a descargar cada dependencia; permite trabajar sin internet.",
			"Se vuelven a descargar al compilar (hace falta internet). No se pierde código tuyo.", true, nil,
			[]string{j(cargo, "registry"), j(cargo, "git")}},
		{"Rust · versiones del compilador (rustup)", "rustup, al instalar o actualizar Rust",
			"Son el propio compilador: sin ellas no se compila Rust.",
			"Borrarlas deja Rust sin instalar o sin la versión que piden tus proyectos. Mejor «rustup toolchain uninstall <versión>» para las que no uses.", false, nil,
			[]string{j(rustup, "toolchains")}},
		{"Node · caché de npm", "npm, al instalar paquetes (npm install)", "Instalar paquetes sin descargarlos otra vez.",
			"Se vuelven a descargar en el próximo npm install (internet).", true, []string{"npm", "cache", "clean", "--force"},
			[]string{pick(j(home, ".npm", "_cacache"), j(home, ".npm", "_cacache"), j(local, "npm-cache"))}},
		{"Node · almacén de pnpm", "pnpm, al instalar paquetes", "Todos tus proyectos comparten una sola copia de cada paquete.",
			"«pnpm store prune» sólo quita lo que ningún proyecto usa; borrarlo entero obliga a descargar todo.", true, []string{"pnpm", "store", "prune"},
			[]string{pick(j(home, ".local", "share", "pnpm", "store"), j(home, "Library", "pnpm", "store"), j(local, "pnpm", "store"))}},
		{"Node · caché de yarn", "yarn, al instalar paquetes", "Instalar sin descargar otra vez.", "Se vuelven a descargar (internet).", true, []string{"yarn", "cache", "clean"},
			[]string{pick(j(cache, "yarn"), j(cache, "Yarn"), j(local, "Yarn", "Cache"))}},
		{"Node · caché de bun", "bun, al instalar paquetes", "Instalar sin descargar otra vez.", "Se vuelven a descargar (internet).", true, nil,
			[]string{j(home, ".bun", "install", "cache")}},
		{"Python · caché de pip", "pip, al instalar paquetes", "Instalar sin descargar ni compilar otra vez.", "Se vuelven a descargar (internet).", true, []string{"pip", "cache", "purge"},
			[]string{pick(j(cache, "pip"), j(cache, "pip"), j(local, "pip", "Cache"))}},
		{"Python · caché de uv", "uv, al instalar paquetes", "Entornos nuevos en segundos.", "Se vuelven a descargar (internet).", true, []string{"uv", "cache", "clean"},
			[]string{pick(j(cache, "uv"), j(cache, "uv"), j(local, "uv", "cache"))}},
		{"Python · paquetes de conda", "conda, al crear entornos", "Crear entornos sin descargar.", "«conda clean --all» quita lo que no usa ningún entorno.", true, []string{"conda", "clean", "--all", "-y"},
			[]string{j(home, "miniconda3", "pkgs"), j(home, "anaconda3", "pkgs"), j(home, ".conda", "pkgs")}},
		{"Go · caché de compilación", "go build / go test y el analizador gopls", "Recompilar en segundos.", "La próxima compilación tarda más; se vuelve a llenar.", true, []string{"go", "clean", "-cache"},
			[]string{envOr("GOCACHE", j(cache, "go-build"))}},
		{"Go · módulos descargados", "go, al compilar o con go mod download", "Compilar sin internet.", "Se vuelven a descargar (internet). Los archivos son de sólo lectura: usa el comando oficial.", true, []string{"go", "clean", "-modcache"},
			[]string{envOr("GOMODCACHE", j(gopath, "pkg", "mod"))}},
		{"Java · cachés de Gradle", "Gradle (y Android Studio) al compilar", "Compilar sin descargar dependencias ni repetir tareas.", "La próxima compilación descarga y repite todo; cierra Gradle antes (gradle --stop).", true, nil,
			[]string{j(home, ".gradle", "caches")}},
		{"Java · repositorio de Maven", "Maven al compilar", "Dependencias sin internet.", "Se vuelven a descargar.", true, nil, []string{j(home, ".m2", "repository")}},
		{".NET · paquetes NuGet", "dotnet restore / Visual Studio", "Compilar sin descargar.", "Se vuelven a descargar.", true, []string{"dotnet", "nuget", "locals", "all", "--clear"},
			[]string{j(home, ".nuget", "packages")}},
		{"PHP · caché de Composer", "composer install / update", "Instalar sin descargar otra vez.", "Se vuelven a descargar (internet).", true, []string{"composer", "clear-cache"},
			[]string{pick(j(cache, "composer"), j(cache, "composer"), j(local, "Composer")), j(home, ".composer", "cache")}},
		{"VS Code · cachés", "VS Code al arrancar e instalar extensiones", "Arranca algo más rápido.",
			"Ciérralo antes de borrar: con VS Code abierto puede fallar o perder el estado de la ventana.", false, nil,
			[]string{j(config, "Code", "Cache"), j(config, "Code", "CachedData"), j(config, "Code", "CachedExtensionVSIXs"),
				j(home, ".var", "app", "com.visualstudio.code", "config", "Code", "Cache"), j(home, ".var", "app", "com.visualstudio.code", "config", "Code", "CachedData"),
				j(home, ".var", "app", "com.visualstudio.code", "config", "Code", "CachedExtensionVSIXs")}},
	}
	// ColabIDE: lo que guarda el análisis de código para abrir los proyectos al instante.
	if m, _ := filepath.Glob(j(home, ".colabide", "*", "lsp-cache")); len(m) > 0 {
		c = append(c, diskCand{"ColabIDE · caché del análisis", "este IDE, para no repetir el análisis al abrir un proyecto",
			"Diagnósticos y colores al instante al abrir.", "El primer análisis al abrir cada proyecto vuelve a tardar.", true, nil, m})
	}
	return c
}

func exists(p string) bool { _, err := os.Stat(p); return err == nil }

// Lo que generan las herramientas dentro de cada proyecto.
func projectCands(root string) []diskCand {
	j := func(s ...string) string { return filepath.Join(append([]string{root}, s...)...) }
	var c []diskCand
	if exists(j("Cargo.toml")) {
		c = append(c, diskCand{"Rust · compilaciones (target)",
			"cargo build/run/test cuando compilas tú, y cargo check cuando lo lanza rust-analyzer al guardar",
			"Recompilar en segundos y que el analizador no tenga que empezar de cero.",
			"La próxima compilación (o revisión del IDE) tarda minutos y la carpeta vuelve a crecer. Es seguro: sólo hay archivos generados.",
			true, []string{"cargo", "clean"}, []string{j("target")}})
	}
	if exists(j("package.json")) {
		c = append(c, diskCand{"Node · paquetes del proyecto (node_modules)", "npm/pnpm/yarn install",
			"El proyecto se puede ejecutar y el IDE entiende los paquetes.",
			"Hay que volver a ejecutar «npm install» (internet) antes de usarlo. Si alguien tocó archivos dentro a mano, se pierden.",
			false, nil, []string{j("node_modules")}})
		c = append(c, diskCand{"Node · cachés de compilación", "Next.js, Nuxt, Turbo, Vite, Parcel…", "Recompilar más rápido.", "La próxima compilación tarda más.", true, nil,
			[]string{j(".next"), j(".nuxt"), j(".turbo"), j(".parcel-cache"), j("node_modules", ".vite"), j("node_modules", ".cache")}})
	}
	for _, v := range []string{".venv", "venv", "env"} {
		if exists(j(v, "pyvenv.cfg")) {
			c = append(c, diskCand{"Python · entorno virtual (" + v + ")", "python -m venv / uv / poetry",
				"Los paquetes del proyecto aislados del resto del sistema.",
				"Hay que recrearlo e instalar los paquetes otra vez; si se instalaron a mano sin requirements.txt/pyproject, no sabrás cuáles eran.",
				false, nil, []string{j(v)}})
		}
	}
	if exists(j("composer.json")) {
		c = append(c, diskCand{"PHP · paquetes del proyecto (vendor)", "composer install", "El proyecto se puede ejecutar.",
			"Hay que ejecutar «composer install» (internet). Algunos proyectos guardan vendor/ en git a propósito: revisa antes.", false, nil, []string{j("vendor")}})
	}
	if exists(j("build.gradle")) || exists(j("build.gradle.kts")) {
		c = append(c, diskCand{"Java · compilaciones de Gradle", "gradle build / Android Studio", "Recompilar más rápido.", "La próxima compilación tarda más.", true, nil,
			[]string{j("build"), j(".gradle")}})
	}
	if m, _ := filepath.Glob(j("*.csproj")); len(m) > 0 {
		c = append(c, diskCand{".NET · compilaciones (bin, obj)", "dotnet build / Visual Studio", "Recompilar más rápido.", "La próxima compilación tarda más.", true, nil,
			[]string{j("bin"), j("obj")}})
	}
	if exists(j("project.godot")) {
		c = append(c, diskCand{"Godot · importaciones (.godot)", "el editor de Godot al importar modelos, texturas y sonidos",
			"Abrir el proyecto sin reimportar todos los recursos.", "Al abrirlo, Godot reimporta todo (puede tardar mucho con muchos modelos 3D).", true, nil,
			[]string{j(".godot")}})
	}
	return c
}

// Tamaño con tiempo máximo (no sigue enlaces).
func dirSize(p string, deadline time.Time) (int64, bool) {
	var total int64
	whole := true
	_ = filepath.WalkDir(p, func(_ string, d fs.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if time.Now().After(deadline) {
			whole = false
			return filepath.SkipAll
		}
		if d.Type().IsRegular() {
			if i, e := d.Info(); e == nil {
				total += i.Size()
			}
		}
		return nil
	})
	return total, whole
}

// Último uso aproximado: lo más reciente entre la carpeta y lo que tiene dentro.
func lastUsed(p string) int64 {
	var t time.Time
	if i, err := os.Stat(p); err == nil {
		t = i.ModTime()
	}
	if es, err := os.ReadDir(p); err == nil {
		for _, e := range es {
			if i, err := e.Info(); err == nil && i.ModTime().After(t) {
				t = i.ModTime()
			}
		}
	}
	return t.Unix()
}

func howOf(cmd []string) string {
	if len(cmd) > 0 {
		if _, err := exec.LookPath(cmd[0]); err == nil {
			return "comando oficial: " + strings.Join(cmd, " ")
		}
	}
	return "borrar la carpeta"
}

var diskLast struct {
	sync.Mutex
	items map[string]diskItem
}

// Escanea las cachés globales y las de cada proyecto (el abierto y los recientes).
func diskScan(roots []string, perItem time.Duration) []diskItem {
	var items []diskItem
	got := map[string]bool{}
	add := func(kind, project, dir string, cs []diskCand) {
		for _, c := range cs {
			// Una fila por herramienta, con todas sus carpetas (sin repetir rutas).
			var ps []string
			for _, p := range c.paths {
				if p != "" && !got[p] && exists(p) {
					got[p] = true
					ps = append(ps, p)
				}
			}
			if len(ps) == 0 {
				continue
			}
			shown := ps[0]
			if len(ps) > 1 {
				shown = commonParent(ps)
			}
			items = append(items, diskItem{ID: kind + "|" + dir + "|" + c.name, Name: c.name, Kind: kind, Project: project, Path: shown, Paths: ps,
				Who: c.who, Benefit: c.benefit, Risk: c.risk, Safe: c.safe, How: howOf(c.cmd), cmd: c.cmd, dir: dir})
		}
	}
	seen := map[string]bool{}
	for _, r := range roots {
		r = filepath.Clean(r)
		if r == "" || r == "." || seen[r] || !exists(r) {
			continue
		}
		seen[r] = true
		add("proyecto", filepath.Base(r), r, projectCands(r))
	}
	add("global", "", "", globalCands())
	// Dos a la vez: medir es leer el disco y la PC puede ser modesta.
	sem := make(chan struct{}, 2)
	var wg sync.WaitGroup
	for i := range items {
		wg.Add(1)
		go func(it *diskItem) {
			defer wg.Done()
			sem <- struct{}{}
			defer func() { <-sem }()
			it.Whole = true
			for _, p := range it.Paths {
				b, w := dirSize(p, time.Now().Add(perItem))
				it.Bytes += b
				it.Whole = it.Whole && w
				if t := lastUsed(p); t > it.LastUsed {
					it.LastUsed = t
				}
			}
		}(&items[i])
	}
	wg.Wait()
	// Las cachés globales casi vacías sólo estorban.
	kept := items[:0]
	for _, it := range items {
		if it.Kind == "proyecto" || it.Bytes >= 1<<20 {
			kept = append(kept, it)
		}
	}
	items = kept
	sort.SliceStable(items, func(a, b int) bool {
		if items[a].Kind != items[b].Kind {
			return items[a].Kind == "proyecto"
		}
		return items[a].Bytes > items[b].Bytes
	})
	diskLast.Lock()
	diskLast.items = map[string]diskItem{}
	for _, it := range items {
		diskLast.items[it.ID] = it
	}
	diskLast.Unlock()
	return items
}

// Limpia una entrada del último escaneo (nunca una ruta que no salió en él).
func diskClean(ctx context.Context, id string) (int64, string, error) {
	diskLast.Lock()
	it, ok := diskLast.items[id]
	diskLast.Unlock()
	if !ok {
		return 0, "", errors.New("esa carpeta no salió en el último escaneo: vuelve a escanear")
	}
	home, _ := os.UserHomeDir()
	for _, p := range it.Paths {
		c := filepath.Clean(p)
		if c == "/" || c == filepath.Clean(home) || len(c) < 8 {
			return 0, "", errors.New("ruta peligrosa, no se toca: " + c)
		}
	}
	size := func() int64 {
		var t int64
		for _, p := range it.Paths {
			b, _ := dirSize(p, time.Now().Add(5*time.Second))
			t += b
		}
		return t
	}
	before := size()
	how := "borrada la carpeta"
	ran := false
	if len(it.cmd) > 0 {
		if bin, err := exec.LookPath(it.cmd[0]); err == nil {
			cctx, cancel := context.WithTimeout(ctx, 10*time.Minute)
			defer cancel()
			c := exec.CommandContext(cctx, bin, it.cmd[1:]...)
			if it.dir != "" {
				c.Dir = it.dir
			}
			if out, err := c.CombinedOutput(); err != nil {
				return 0, "", errors.New(strings.Join(it.cmd, " ") + ": " + strings.TrimSpace(string(out)))
			}
			how, ran = "ejecutado «"+strings.Join(it.cmd, " ")+"»", true
		}
	}
	if !ran {
		// Archivos de sólo lectura (p. ej. módulos de Go): dar permiso de escritura antes.
		for _, p := range it.Paths {
			_ = filepath.WalkDir(p, func(q string, d fs.DirEntry, err error) error {
				if err == nil && d.IsDir() {
					_ = os.Chmod(q, 0o755)
				}
				return nil
			})
			if err := os.RemoveAll(p); err != nil {
				return 0, "", err
			}
		}
	}
	return before - size(), how, nil
}

// Carpeta común a varias rutas, para enseñar una sola.
func commonParent(ps []string) string {
	c := filepath.Dir(ps[0])
	for _, p := range ps[1:] {
		for c != "/" && c != "." && !strings.HasPrefix(p, c+string(filepath.Separator)) {
			c = filepath.Dir(c)
		}
	}
	return c + string(filepath.Separator) + "… (" + itoa(len(ps)) + " carpetas)"
}

func itoa(n int) string {
	s := ""
	for {
		s = string(rune('0'+n%10)) + s
		n /= 10
		if n == 0 {
			return s
		}
	}
}
