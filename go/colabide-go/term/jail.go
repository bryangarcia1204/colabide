//go:build linux

package term

// Cárcel para la terminal (y las órdenes) de un invitado en el equipo del anfitrión.
//
// colabide-go se relanza con "sandbox-jail" en espacios de nombres nuevos (usuario, montajes,
// procesos, IPC, nombre de equipo y, salvo que el anfitrión dé red, también red). Dentro monta
// una raíz nueva en memoria con sólo esto:
//
//	/proyecto            el proyecto (sólo lectura salvo permiso write; sin ejecución salvo que el anfitrión lo permita)
//	/usr/bin             SÓLO los programas que el anfitrión permite (uno a uno)
//	/usr/lib, /usr/lib64, /usr/share, /etc   del sistema, sólo lectura (bibliotecas, datos)
//	/tmp, /home/invitado en memoria, sin ejecución
//	/dev                 null, zero, full, random, urandom, tty y su propio pty
//	/proc                sólo sus procesos
//
// Luego suelta toda capacidad, activa no_new_privs (sudo, su, pkexec y cualquier setuid no
// sirven de nada), Landlock (ejecutar sólo lo permitido; escribir sólo en el proyecto si tiene
// write, /tmp y su home) y seccomp (sin montar, sin espacios de nombres nuevos, sin ptrace, bpf,
// io_uring, memfd ejecutable, módulos, llamadas x32…). El entorno es nuevo: nada de las variables
// del anfitrión (claves, tokens) llega dentro.

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"sort"
	"strings"
	"syscall"
	"unsafe"
)

// JailSpec: lo que el anfitrión decide; el invitado no toca nada de esto.
type JailSpec struct {
	Root     string            `json:"root"`      // carpeta vacía del anfitrión donde se monta la raíz nueva
	Project  string            `json:"project"`   // carpeta del proyecto en el anfitrión
	Write    bool              `json:"write"`     // el invitado tiene permiso write
	Exec     bool              `json:"exec"`      // puede ejecutar programas del proyecto (./script, binarios)
	Programs map[string]string `json:"programs"`  // nombre dentro de /usr/bin → archivo real
	ExecDirs []string          `json:"exec_dirs"` // carpetas con ejecución (libexec de git, herramientas del home)
	ReadDirs []string          `json:"read_dirs"` // carpetas extra de sólo lectura (mismo camino)
	PathDirs []string          `json:"path_dirs"` // carpetas extra del PATH (dentro)
	TTY      string            `json:"tty"`       // esclavo del pty de esta terminal
	Argv     []string          `json:"argv"`
	Lang     string            `json:"lang"`
	Net      bool              `json:"net"` // red del anfitrión (sólo algunos puertos)
}

// Nunca dentro, aunque el anfitrión los ponga: o escalan privilegios o crean espacios de
// nombres / montajes (y además no funcionarían con no_new_privs).
var jailNever = map[string]bool{"sudo": true, "su": true, "doas": true, "pkexec": true, "runuser": true, "chroot": true,
	"unshare": true, "nsenter": true, "setpriv": true, "capsh": true, "mount": true, "umount": true, "newuidmap": true,
	"newgidmap": true, "bwrap": true, "systemd-run": true, "machinectl": true, "setcap": true, "chown": true, "passwd": true,
	"podman": true, "docker": true, "kubectl": true, "ssh": true, "scp": true, "sftp": true, "nc": true, "ncat": true, "socat": true}

var jailNameRe = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._+-]{0,63}$`)

// DefaultGuestPrograms: leer y moverse por el proyecto, sin nada que dañe al anfitrión.
var DefaultGuestPrograms = []string{"bash", "sh", "ls", "cat", "less", "more", "head", "tail", "grep", "egrep", "fgrep", "rg",
	"find", "wc", "sort", "uniq", "cut", "tr", "diff", "cmp", "file", "stat", "du", "df", "tree", "pwd", "echo", "printf",
	"true", "false", "date", "whoami", "id", "basename", "dirname", "realpath", "readlink", "tac", "nl", "column", "xxd",
	"od", "md5sum", "sha1sum", "sha256sum", "jq", "clear", "tput", "which", "git", "awk", "sed", "env", "test", "sleep", "tee", "touch", "mkdir", "cp", "mv", "rm"}

// ResolvePrograms (en el anfitrión): de nombres a archivos reales, con lo que necesiten
// (intérprete de un script, libexec, carpeta de la herramienta en el home). Devuelve también
// avisos para el anfitrión (no encontrado, prohibido, intérprete añadido).
func ResolvePrograms(names []string, home string) (progs map[string]string, execDirs, pathDirs []string, notes []string) {
	progs = map[string]string{}
	seenDir := map[string]bool{}
	addDir := func(list *[]string, d string) {
		if d != "" && !seenDir[d] {
			seenDir[d] = true
			*list = append(*list, d)
		}
	}
	var add func(name string, depth int, why string)
	add = func(name string, depth int, why string) {
		if depth > 3 || progs[name] != "" {
			return
		}
		if !jailNameRe.MatchString(name) {
			notes = append(notes, fmt.Sprintf("%q: nombre no válido", name))
			return
		}
		if jailNever[name] {
			notes = append(notes, name+": nunca se permite a invitados (escala privilegios o sale del aislamiento)")
			return
		}
		p, err := jailLookPath(name, home)
		if err != nil {
			if name == "[" || name == "test" || name == "echo" || name == "printf" || name == "true" || name == "false" || name == "pwd" {
				return // también son órdenes internas de bash
			}
			notes = append(notes, name+": no está instalado")
			return
		}
		real, err := filepath.EvalSymlinks(p)
		if err != nil {
			return
		}
		if jailNever[filepath.Base(real)] {
			notes = append(notes, name+": apunta a "+filepath.Base(real)+", que nunca se permite")
			return
		}
		switch {
		case home != "" && strings.HasPrefix(real, home+"/"):
			// Herramienta de un gestor conocido en el home (cargo, nvm, go, bun, deno, pyenv): su
			// carpeta, en el mismo sitio. Un binario suelto (~/.local/bin): sólo él. Nada más del home.
			rel := strings.Split(strings.TrimPrefix(real, home+"/"), "/")
			if top, ok := jailHomeTools[rel[0]]; ok && len(rel) > 1 {
				addDir(&execDirs, filepath.Join(home, top))
				if rel[0] == ".cargo" {
					addDir(&execDirs, filepath.Join(home, ".rustup"))
				}
				addDir(&pathDirs, filepath.Dir(p))
				progs[name] = "@" + p // ya visible por su carpeta
			} else if rel[0] == ".local" && len(rel) == 3 && rel[1] == "bin" {
				progs[name] = real
			} else {
				notes = append(notes, name+": está en una carpeta del home que no se comparte")
				return
			}
		case strings.HasPrefix(real, "/usr/local/") || strings.HasPrefix(real, "/opt/"):
			parts := strings.Split(strings.TrimPrefix(real, "/"), "/")
			if len(parts) >= 4 && parts[2] != "bin" && parts[2] != "sbin" {
				top := "/" + strings.Join(parts[:3], "/")
				if parts[0] == "opt" {
					top = "/" + strings.Join(parts[:2], "/")
				}
				addDir(&execDirs, top)
				addDir(&pathDirs, filepath.Dir(real))
				progs[name] = "@" + real
			} else {
				progs[name] = real
			}
		default:
			progs[name] = real
		}
		for _, lx := range []string{"/usr/libexec/" + name, "/usr/libexec/" + name + "-core"} {
			if fi, err := os.Stat(lx); err == nil && fi.IsDir() {
				addDir(&execDirs, lx)
			}
		}
		// Script: su intérprete también (si no, no arrancaría).
		if b, err := os.ReadFile(real); err == nil && len(b) > 2 && b[0] == '#' && b[1] == '!' {
			line := strings.Fields(strings.SplitN(string(b[2:min(len(b), 256)]), "\n", 2)[0])
			if len(line) > 0 {
				interp := filepath.Base(line[0])
				if interp == "env" && len(line) > 1 {
					add("env", depth+1, name)
					interp = line[len(line)-1]
					if strings.HasPrefix(interp, "-") {
						return
					}
				}
				if progs[interp] == "" && !jailNever[interp] {
					notes = append(notes, fmt.Sprintf("%s es un script: se permite también %s", name, interp))
				}
				add(interp, depth+1, name)
			}
		}
		_ = why
	}
	for _, n := range names {
		add(strings.TrimSpace(n), 0, "")
	}
	// El shell siempre (sin él no hay terminal).
	add("bash", 0, "")
	if progs["sh"] == "" && progs["bash"] != "" {
		progs["sh"] = progs["bash"]
	}
	sort.Strings(execDirs)
	return progs, execDirs, pathDirs, notes
}

// Gestores de herramientas del home cuya carpeta puede verse (sólo lectura) en la celda.
var jailHomeTools = map[string]string{".cargo": ".cargo", ".rustup": ".rustup", ".nvm": ".nvm", "go": "go", ".bun": ".bun",
	".deno": ".deno", ".pyenv": ".pyenv", ".volta": ".volta", ".sdkman": ".sdkman"}

// jailLookPath busca un programa sólo en las carpetas del sistema y de esos gestores: nunca en
// el PATH del anfitrión (puede llevar carpetas propias con cualquier cosa).
func jailLookPath(name, home string) (string, error) {
	dirs := []string{"/usr/local/bin", "/usr/bin", "/bin", "/usr/local/sbin", "/usr/sbin", "/sbin"}
	if home != "" {
		dirs = append(dirs, filepath.Join(home, ".cargo/bin"), filepath.Join(home, "go/bin"), filepath.Join(home, ".bun/bin"),
			filepath.Join(home, ".deno/bin"), filepath.Join(home, ".pyenv/shims"), filepath.Join(home, ".volta/bin"), filepath.Join(home, ".local/bin"))
		if nv := os.Getenv("NVM_BIN"); nv != "" && strings.HasPrefix(nv, filepath.Join(home, ".nvm")+"/") {
			dirs = append(dirs, nv)
		}
	}
	for _, d := range dirs {
		if p := filepath.Join(d, name); fileIsExec(p) {
			return p, nil
		}
	}
	return "", exec.ErrNotFound
}

// JailCmd (en el anfitrión): la orden que relanza colabide-go dentro de la cárcel.
func JailCmd(self string, spec JailSpec, net bool) (*exec.Cmd, error) {
	spec.Net = net
	b, err := json.Marshal(spec)
	if err != nil {
		return nil, err
	}
	cmd := exec.Command(self, "sandbox-jail")
	// Sólo esto: nada del entorno del anfitrión.
	cmd.Env = []string{"COLABIDE_JAIL=" + string(b)}
	uid, gid := os.Getuid(), os.Getgid()
	flags := uintptr(syscall.CLONE_NEWUSER | syscall.CLONE_NEWNS | syscall.CLONE_NEWPID | syscall.CLONE_NEWIPC | syscall.CLONE_NEWUTS)
	if !net {
		flags |= syscall.CLONE_NEWNET
	}
	cmd.SysProcAttr = &syscall.SysProcAttr{
		Cloneflags:                 flags,
		UidMappings:                []syscall.SysProcIDMap{{ContainerID: uid, HostID: uid, Size: 1}},
		GidMappings:                []syscall.SysProcIDMap{{ContainerID: gid, HostID: gid, Size: 1}},
		GidMappingsEnableSetgroups: false,
		// Para montar la raíz nueva; se sueltan antes de ejecutar nada del invitado.
		AmbientCaps: []uintptr{21 /* CAP_SYS_ADMIN */, 8 /* CAP_SETPCAP */},
		Pdeathsig:   syscall.SIGKILL,
	}
	cmd.Dir = "/"
	return cmd, nil
}

const (
	msRdonly = syscall.MS_RDONLY
	msNosuid = syscall.MS_NOSUID
	msNodev  = syscall.MS_NODEV
	msNoexec = syscall.MS_NOEXEC
)

func jailBind(src, dst string, extra uintptr) error {
	fi, err := os.Stat(src)
	if err != nil {
		return err
	}
	if fi.IsDir() {
		if err := os.MkdirAll(dst, 0o755); err != nil {
			return err
		}
	} else {
		if err := os.MkdirAll(filepath.Dir(dst), 0o755); err != nil {
			return err
		}
		if _, err := os.Lstat(dst); err != nil {
			f, err := os.OpenFile(dst, os.O_CREATE|os.O_WRONLY, 0o644)
			if err != nil {
				return err
			}
			f.Close()
		}
	}
	if err := syscall.Mount(src, dst, "", syscall.MS_BIND|syscall.MS_REC, ""); err != nil {
		return fmt.Errorf("montar %s: %w", src, err)
	}
	// Al remontar hay que repetir las opciones que el anfitrión ya tenía (si no, EPERM).
	locked := lockedFlags(src)
	if err := syscall.Mount("", dst, "", syscall.MS_BIND|syscall.MS_REMOUNT|msNosuid|msNodev|locked|extra, ""); err != nil {
		return fmt.Errorf("remontar %s: %w", src, err)
	}
	return nil
}

// lockedFlags: las opciones del montaje de src que no se pueden quitar al remontar (statfs
// usa sus propios bits ST_*: se traducen a MS_*).
func lockedFlags(src string) uintptr {
	var st syscall.Statfs_t
	if syscall.Statfs(src, &st) != nil {
		return 0
	}
	f := uintptr(st.Flags)
	var out uintptr
	for st, ms := range map[uintptr]uintptr{1: syscall.MS_RDONLY, 2: syscall.MS_NOSUID, 4: syscall.MS_NODEV, 8: syscall.MS_NOEXEC,
		1024: syscall.MS_NOATIME, 2048: syscall.MS_NODIRATIME, 4096: syscall.MS_RELATIME} {
		if f&st != 0 {
			out |= ms
		}
	}
	return out
}

// jailDev: un dispositivo del anfitrión (null, zero…) en el /dev nuevo.
func jailDev(src, dst string) error {
	f, err := os.OpenFile(dst, os.O_CREATE|os.O_WRONLY, 0o666)
	if err != nil {
		return err
	}
	f.Close()
	return syscall.Mount(src, dst, "", syscall.MS_BIND, "")
}

func jailTmpfs(dst, opts string, extra uintptr) error {
	if err := os.MkdirAll(dst, 0o755); err != nil {
		return err
	}
	return syscall.Mount("tmpfs", dst, "tmpfs", msNosuid|msNodev|extra, opts)
}

// JailSensitive: entradas de la raíz del proyecto que ejecutan código en el anfitrión o guardan
// secretos (nunca escribibles por el invitado).
func JailSensitive(name string) bool {
	l := strings.ToLower(name)
	switch l {
	case ".git", ".vscode", ".claude", ".idea", ".mcp.json", ".cargo", ".devcontainer", ".colabide", ".env", ".envrc", ".netrc",
		".npmrc", ".pypirc", ".git-credentials", ".ssh", ".gnupg", ".direnv", ".github", ".husky", ".pre-commit-config.yaml",
		// código que el anfitrión ejecuta sin mirarlo (dependencias instaladas, bytecode)
		"node_modules", ".venv", "venv", "__pycache__":
		return true
	}
	return strings.HasPrefix(l, ".env.")
}

// JailMain atiende "colabide-go sandbox-jail" (ya dentro de los espacios de nombres). No vuelve
// si va bien: termina en exec del shell del invitado.
func JailMain() error {
	runtime.LockOSThread() // capacidades y no_new_privs son por hilo: todo en éste, y el exec también
	var sp JailSpec
	if err := json.Unmarshal([]byte(os.Getenv("COLABIDE_JAIL")), &sp); err != nil {
		return fmt.Errorf("sandbox-jail: %v", err)
	}
	if sp.Root == "" || sp.Project == "" || len(sp.Argv) == 0 {
		return errors.New("sandbox-jail: faltan datos")
	}
	R := sp.Root
	if err := syscall.Mount("", "/", "", syscall.MS_REC|syscall.MS_PRIVATE, ""); err != nil {
		return fmt.Errorf("propagación: %v", err)
	}
	if err := jailTmpfs(R, "size=16m,mode=755", 0); err != nil {
		return fmt.Errorf("raíz: %v", err)
	}
	must := func(err error) {
		if err != nil {
			panic(err)
		}
	}
	var setupErr error
	func() {
		defer func() {
			if r := recover(); r != nil {
				setupErr = fmt.Errorf("%v", r)
			}
		}()
		// Sistema: sólo lectura.
		for _, d := range []string{"/usr/lib", "/usr/lib64", "/usr/share"} {
			if real, err := filepath.EvalSymlinks(d); err == nil {
				var extra uintptr = msRdonly
				if d == "/usr/share" {
					extra |= msNoexec
				}
				must(jailBind(real, filepath.Join(R, d), extra))
			}
		}
		must(jailBind("/etc", filepath.Join(R, "etc"), msRdonly|msNoexec))
		// Programas permitidos, uno a uno, en /usr/bin.
		must(jailTmpfs(filepath.Join(R, "usr/bin"), "size=1m,mode=755", 0))
		for name, real := range sp.Programs {
			if strings.HasPrefix(real, "@") || !jailNameRe.MatchString(name) {
				continue
			}
			must(jailBind(real, filepath.Join(R, "usr/bin", name), msRdonly))
		}
		must(syscall.Mount("", filepath.Join(R, "usr/bin"), "", syscall.MS_REMOUNT|msRdonly|msNosuid|msNodev, ""))
		for _, d := range sp.ExecDirs {
			must(jailBind(d, filepath.Join(R, d), msRdonly))
		}
		for _, d := range sp.ReadDirs {
			if _, err := os.Stat(d); err == nil {
				must(jailBind(d, filepath.Join(R, d), msRdonly|msNoexec))
			}
		}
		for l, t := range map[string]string{"bin": "usr/bin", "sbin": "usr/bin", "lib": "usr/lib", "lib64": "usr/lib64"} {
			must(os.Symlink(t, filepath.Join(R, l)))
		}
		// Proyecto.
		var pf uintptr
		if !sp.Write {
			pf |= msRdonly
		}
		if !sp.Exec {
			pf |= msNoexec
		}
		must(jailBind(sp.Project, filepath.Join(R, "proyecto"), pf))
		// Dentro del proyecto: lo que ejecuta código en el anfitrión, sólo lectura aunque haya
		// write (.git con sus hooks y config, .vscode, .claude, .mcp.json…); los secretos, tapados.
		ents, _ := os.ReadDir(sp.Project)
		for _, e := range ents {
			n := e.Name()
			l := strings.ToLower(n)
			dst := filepath.Join(R, "proyecto", n)
			switch {
			case l == ".colabide" || l == ".env" || strings.HasPrefix(l, ".env.") || l == ".envrc" || l == ".netrc" || l == ".npmrc" ||
				l == ".pypirc" || l == ".git-credentials" || l == ".ssh" || l == ".gnupg" || l == ".direnv":
				if e.IsDir() {
					must(syscall.Mount("tmpfs", dst, "tmpfs", msNosuid|msNodev|msNoexec|msRdonly, "size=4k,mode=500"))
				} else if e.Type().IsRegular() {
					must(syscall.Mount("/dev/null", dst, "", syscall.MS_BIND, ""))
				}
			case l == ".git" || l == ".vscode" || l == ".claude" || l == ".idea" || l == ".mcp.json" || l == ".cargo" || l == ".devcontainer":
				if e.IsDir() || e.Type().IsRegular() {
					must(jailBind(filepath.Join(sp.Project, n), dst, msRdonly|msNoexec))
				}
			}
		}
		if _, err := os.Stat(filepath.Join(sp.Project, ".git/config")); err == nil {
			// La config puede llevar el token del remoto en la URL.
			must(syscall.Mount("/dev/null", filepath.Join(R, "proyecto/.git/config"), "", syscall.MS_BIND, ""))
		}
		must(jailTmpfs(filepath.Join(R, "tmp"), "size=256m,mode=1777", msNoexec))
		must(jailTmpfs(filepath.Join(R, "home/invitado"), "size=64m,mode=700", msNoexec))
		must(jailTmpfs(filepath.Join(R, "run"), "size=1m,mode=755", msNoexec))
		must(os.MkdirAll(filepath.Join(R, "var/tmp"), 0o755))
		// Usuario "invitado" (no se ve el nombre del anfitrión).
		must(os.MkdirAll(filepath.Join(R, ".jail"), 0o755))
		uid, gid := os.Getuid(), os.Getgid()
		must(os.WriteFile(filepath.Join(R, ".jail/passwd"), []byte(fmt.Sprintf("invitado:x:%d:%d:Invitado:/home/invitado:/usr/bin/bash\nnobody:x:65534:65534::/:/sbin/nologin\n", uid, gid)), 0o644))
		must(os.WriteFile(filepath.Join(R, ".jail/group"), []byte(fmt.Sprintf("invitado:x:%d:\nnobody:x:65534:\n", gid)), 0o644))
		must(os.WriteFile(filepath.Join(R, ".jail/hostname"), []byte("colabide\n"), 0o644))
		must(jailBind(filepath.Join(R, ".jail/passwd"), filepath.Join(R, "etc/passwd"), msRdonly))
		must(jailBind(filepath.Join(R, ".jail/group"), filepath.Join(R, "etc/group"), msRdonly))
		must(jailBind(filepath.Join(R, ".jail/hostname"), filepath.Join(R, "etc/hostname"), msRdonly))
		// Dispositivos mínimos y su propio pty (no los del anfitrión).
		must(jailTmpfs(filepath.Join(R, "dev"), "size=64k,mode=755", msNoexec))
		for _, d := range []string{"null", "zero", "full", "random", "urandom", "tty"} {
			must(jailDev("/dev/"+d, filepath.Join(R, "dev", d)))
		}
		must(jailTmpfs(filepath.Join(R, "dev/shm"), "size=64m,mode=1777", msNoexec))
		must(os.MkdirAll(filepath.Join(R, "proc"), 0o555))
		must(syscall.Mount("proc", filepath.Join(R, "proc"), "proc", msNosuid|msNodev|msNoexec, ""))
		must(syscall.Sethostname([]byte("colabide")))
		// Raíz nueva; la vieja desaparece.
		old := filepath.Join(R, ".viejo")
		must(os.MkdirAll(old, 0o700))
		must(syscall.PivotRoot(R, old))
		must(syscall.Chdir("/"))
		must(syscall.Unmount("/.viejo", syscall.MNT_DETACH))
		must(os.Remove("/.viejo"))
		must(syscall.Mount("", "/", "", syscall.MS_REMOUNT|msRdonly|msNosuid|msNodev, ""))
	}()
	if setupErr != nil {
		return fmt.Errorf("sandbox-jail: %v", setupErr)
	}
	// Fuera capacidades: límite, ambiente y conjuntos (antes de ejecutar nada del invitado).
	for c := 0; c < 64; c++ {
		_, _, _ = syscall.Syscall(syscall.SYS_PRCTL, 24 /* PR_CAPBSET_DROP */, uintptr(c), 0)
	}
	_, _, _ = syscall.Syscall6(syscall.SYS_PRCTL, 47 /* PR_CAP_AMBIENT */, 4 /* CLEAR_ALL */, 0, 0, 0, 0)
	hdr := struct {
		version uint32
		pid     int32
	}{0x20080522, 0}
	var data [2]struct{ eff, perm, inh uint32 }
	if _, _, e := syscall.Syscall(syscall.SYS_CAPSET, uintptr(unsafe.Pointer(&hdr)), uintptr(unsafe.Pointer(&data[0])), 0); e != 0 {
		return fmt.Errorf("capset: %v", e)
	}
	// Landlock: leer todo lo visible (ya es sólo lo montado), ejecutar sólo lo permitido.
	rules := []LLRule{{"/", llReadFile | llReadDir}}
	for name := range sp.Programs {
		rules = append(rules, LLRule{"/usr/bin/" + name, llExecute | llReadFile})
	}
	for _, g := range []string{"/usr/lib64/ld-linux*.so*", "/usr/lib/ld-linux*.so*"} {
		m, _ := filepath.Glob(g)
		for _, p := range m {
			rules = append(rules, LLRule{p, llExecute | llReadFile})
		}
	}
	for _, d := range sp.ExecDirs {
		rules = append(rules, LLRule{d, llRead})
	}
	write := uint64(llReadFile | llReadDir | llWriteAll | llRefer | llTruncate)
	if sp.Write {
		r := write
		if sp.Exec {
			r |= llExecute
		}
		// En la raíz del proyecto sólo se editan los archivos que ya hay: nada de crear, borrar
		// ni renombrar entradas. Si no, el invitado podría crear .vscode/mcp.json, .mcp.json,
		// .git (hooks, fsmonitor), .claude/settings.json o .envrc que el anfitrión acabe
		// ejecutando. Dentro de cada carpeta normal, escritura completa.
		root := uint64(llReadFile | llReadDir | llWriteFile | llTruncate)
		if sp.Exec {
			root |= llExecute
		}
		rules = append(rules, LLRule{"/proyecto", root})
		ents, _ := os.ReadDir("/proyecto")
		for _, e := range ents {
			if e.IsDir() && !JailSensitive(e.Name()) {
				rules = append(rules, LLRule{"/proyecto/" + e.Name(), r})
			}
		}
	} else if sp.Exec {
		rules = append(rules, LLRule{"/proyecto", llRead})
	}
	for _, d := range []string{"/tmp", "/home/invitado", "/dev/shm"} {
		rules = append(rules, LLRule{d, write})
	}
	for _, d := range []string{"/dev/null", "/dev/zero", "/dev/full", "/dev/tty", "/dev/urandom", "/dev/random"} {
		rules = append(rules, LLRule{d, llReadFile | llWriteFile})
	}
	if sp.TTY != "" {
		rules = append(rules, LLRule{sp.TTY, llReadFile | llWriteFile})
	}
	var ports []uint16
	if sp.Net {
		ports = JailNetPorts
	}
	if err := LandlockRulesEx(rules, true, ports); err != nil {
		return err
	}
	if err := Seccomp(); err != nil {
		return err
	}
	_ = os.Chdir("/proyecto")
	path := "/usr/bin"
	for _, d := range sp.PathDirs {
		path += ":" + d
	}
	lang := sp.Lang
	if lang == "" {
		lang = "C.UTF-8"
	}
	env := []string{"PATH=" + path, "HOME=/home/invitado", "USER=invitado", "LOGNAME=invitado", "SHELL=/usr/bin/bash",
		"TERM=xterm-256color", "COLORTERM=truecolor", "LANG=" + lang, "HISTFILE=/dev/null", "COLABIDE_SANDBOX=1",
		"PS1=\\[\\e[36m\\]invitado@colabide\\[\\e[0m\\]:\\w\\$ ", "PWD=/proyecto"}
	prog := sp.Argv[0]
	if !strings.Contains(prog, "/") {
		for _, d := range strings.Split(path, ":") {
			if c := filepath.Join(d, prog); fileIsExec(c) {
				prog = c
				break
			}
		}
	}
	return syscall.Exec(prog, sp.Argv, env)
}
