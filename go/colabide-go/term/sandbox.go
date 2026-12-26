//go:build linux

package term

// Aislamiento de lo que lanza un invitado (permisos terminal/execute) en el equipo del
// anfitrión: Landlock (sólo puede escribir en el proyecto y /tmp; leer, en el sistema y el
// proyecto, no en el resto del home) y seccomp (sin ptrace, mount, bpf, módulos, reinicio…).
// Como Go no puede ejecutar código entre fork y exec, colabide-go se relanza a sí mismo con
// "sandbox-exec": aplica las reglas y hace exec del programa.

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"syscall"
	"unsafe"
)

const (
	sysLandlockCreateRuleset = 444
	sysLandlockAddRule       = 445
	sysLandlockRestrictSelf  = 446
	landlockRulePathBeneath  = 1
	prSetNoNewPrivs          = 38
	oPath                    = 0x200000 // O_PATH
	prSetSeccomp             = 22
	seccompModeFilter        = 2
)

// Derechos de acceso de Landlock (ABI 1..3).
const (
	llExecute    = 1 << 0
	llWriteFile  = 1 << 1
	llReadFile   = 1 << 2
	llReadDir    = 1 << 3
	llRemoveDir  = 1 << 4
	llRemoveFile = 1 << 5
	llMakeChar   = 1 << 6
	llMakeDir    = 1 << 7
	llMakeReg    = 1 << 8
	llMakeSock   = 1 << 9
	llMakeFifo   = 1 << 10
	llMakeBlock  = 1 << 11
	llMakeSym    = 1 << 12
	llRefer      = 1 << 13 // ABI 2
	llTruncate   = 1 << 14 // ABI 3
)

const llRead = llExecute | llReadFile | llReadDir
const llWriteAll = llWriteFile | llRemoveDir | llRemoveFile | llMakeChar | llMakeDir | llMakeReg | llMakeSock |
	llMakeFifo | llMakeBlock | llMakeSym

type rulesetAttr struct {
	handled    uint64
	handledNet uint64 // ABI 4
	scoped     uint64 // ABI 6
}

type netPortRule struct {
	allowed uint64
	port    uint64
}

const (
	landlockRuleNetPort = 2
	llNetBindTCP        = 1 << 0
	llNetConnectTCP     = 1 << 1
	llScopeAbstractUnix = 1 << 0
	llScopeSignal       = 1 << 1
)

// JailNetPorts: con permiso de red, a qué puertos TCP puede conectarse un invitado (git,
// ssh, http/https, DNS). El resto (bases de datos, Docker, paneles de localhost…) no, y
// tampoco abrir puertos para escuchar.
var JailNetPorts = []uint16{22, 53, 80, 443, 9418}

type pathBeneath struct {
	allowed  uint64
	parentFd int32
}

func landlockABI() int {
	r, _, e := syscall.Syscall(sysLandlockCreateRuleset, 0, 0, 1) // LANDLOCK_CREATE_RULESET_VERSION
	if e != 0 {
		return 0
	}
	return int(r)
}

// LLRule: derechos de Landlock bajo una ruta.
type LLRule struct {
	Path   string
	Rights uint64
}

// Landlock restringe este proceso (y lo que lance) a leer en read y escribir en write.
func Landlock(read, write []string) error {
	var rules []LLRule
	for _, p := range read {
		rules = append(rules, LLRule{p, llRead})
	}
	for _, p := range write {
		rules = append(rules, LLRule{p, llRead | llWriteAll | (llRefer | llTruncate)})
	}
	return LandlockRules(rules)
}

// LandlockRules: como Landlock, con derechos a medida por ruta (p. ej. leer sin ejecutar).
// Falla cerrado: sin Landlock en el núcleo, error (no se ejecuta nada sin aislar).
func LandlockRules(rules []LLRule) error {
	return LandlockRulesEx(rules, false, nil)
}

// LandlockRulesEx: además, con `scope` (ABI ≥ 6) el proceso no habla con sockets Unix
// abstractos ni manda señales fuera de su dominio; con `ports` != nil (ABI ≥ 4) sólo se
// conecta por TCP a esos puertos y no puede escuchar en ninguno.
func LandlockRulesEx(rules []LLRule, scope bool, ports []uint16) error {
	abi := landlockABI()
	if abi < 1 {
		return errors.New("el núcleo no tiene Landlock")
	}
	handled := uint64(llRead | llWriteAll)
	if abi >= 2 {
		handled |= llRefer
	}
	if abi >= 3 {
		handled |= llTruncate
	}
	attr := rulesetAttr{handled: handled}
	size := unsafe.Sizeof(attr.handled)
	if ports != nil && abi >= 4 {
		attr.handledNet = llNetBindTCP | llNetConnectTCP
		size = unsafe.Offsetof(attr.scoped)
	}
	if scope && abi >= 6 {
		attr.scoped = llScopeAbstractUnix | llScopeSignal
		size = unsafe.Sizeof(attr)
	}
	fd, _, e := syscall.Syscall(sysLandlockCreateRuleset, uintptr(unsafe.Pointer(&attr)), size, 0)
	if e != 0 {
		return fmt.Errorf("landlock: %v", e)
	}
	defer syscall.Close(int(fd))
	add := func(path string, rights uint64) {
		f, err := syscall.Open(path, oPath|syscall.O_CLOEXEC, 0)
		if err != nil {
			return // no existe: nada que permitir
		}
		defer syscall.Close(f)
		var st syscall.Stat_t
		if syscall.Fstat(f, &st) == nil && st.Mode&syscall.S_IFMT != syscall.S_IFDIR {
			rights &= llExecute | llReadFile | llWriteFile | llTruncate // archivo suelto
		}
		pb := pathBeneath{allowed: rights & handled, parentFd: int32(f)}
		_, _, _ = syscall.Syscall6(sysLandlockAddRule, fd, landlockRulePathBeneath, uintptr(unsafe.Pointer(&pb)), 0, 0, 0)
	}
	for _, r := range rules {
		add(r.Path, r.Rights)
	}
	if attr.handledNet != 0 {
		for _, p := range ports {
			nr := netPortRule{allowed: llNetConnectTCP, port: uint64(p)}
			_, _, _ = syscall.Syscall6(sysLandlockAddRule, fd, landlockRuleNetPort, uintptr(unsafe.Pointer(&nr)), 0, 0, 0)
		}
	}
	if _, _, e := syscall.Syscall6(syscall.SYS_PRCTL, prSetNoNewPrivs, 1, 0, 0, 0, 0); e != 0 {
		return fmt.Errorf("no_new_privs: %v", e)
	}
	if _, _, e := syscall.Syscall(sysLandlockRestrictSelf, fd, 0, 0); e != 0 {
		return fmt.Errorf("landlock_restrict_self: %v", e)
	}
	return nil
}

// Llamadas al sistema que un invitado nunca necesita (x86_64).
var deniedSyscalls = []uint32{
	101, // ptrace
	165, // mount
	166, // umount2
	155, // pivot_root
	161, // chroot
	169, // reboot
	175, // init_module
	313, // finit_module
	176, // delete_module
	246, // kexec_load
	320, // kexec_file_load
	321, // bpf
	298, // perf_event_open
	310, // process_vm_readv
	311, // process_vm_writev
	272, // unshare
	308, // setns
	167, // swapon
	168, // swapoff
	163, // acct
	304, // open_by_handle_at
	250, // keyctl
	248, // add_key
	249, // request_key
	323, // userfaultfd
	425, // io_uring_setup (se salta seccomp en parte y es superficie de ataque del núcleo)
	426, // io_uring_enter
	427, // io_uring_register
	319, // memfd_create (ejecutar código sin archivo)
	322, // execveat (ídem, con un fd)
	139, // sysfs
	134, // uselib
	135, // personality
	312, // kcmp
	428, // open_tree
	429, // move_mount
	430, // fsopen
	431, // fsconfig
	432, // fsmount
	433, // fspick
	442, // mount_setattr
}

// clone/clone3: hilos y procesos sí; espacios de nombres nuevos, no.
const cloneNSMask = 0x00020000 | 0x02000000 | 0x04000000 | 0x08000000 | 0x10000000 | 0x20000000 | 0x40000000

type sockFilter struct {
	code uint16
	jt   uint8
	jf   uint8
	k    uint32
}

type sockFprog struct {
	len    uint16
	filter *sockFilter
}

const (
	bpfLd   = 0x00
	bpfW    = 0x00
	bpfAbs  = 0x20
	bpfJmp  = 0x05
	bpfJeq  = 0x10
	bpfJge  = 0x30
	bpfJset = 0x40
	bpfK    = 0x00
	bpfRet  = 0x06

	seccompRetAllow = 0x7fff0000
	seccompRetErrno = 0x00050000
	seccompRetKill  = 0x80000000
	auditArchX86_64 = 0xc000003e
	eperm           = 1
	enosys          = 38
)

// Seccomp instala un filtro: las llamadas de deniedSyscalls fallan con EPERM.
func Seccomp() error {
	if runtime.GOARCH != "amd64" {
		return errors.New("seccomp: sólo x86_64 por ahora")
	}
	f := []sockFilter{
		{bpfLd | bpfW | bpfAbs, 0, 0, 4}, // arch
		{bpfJmp | bpfJeq | bpfK, 1, 0, auditArchX86_64},
		{bpfRet | bpfK, 0, 0, seccompRetKill},
		{bpfLd | bpfW | bpfAbs, 0, 0, 0}, // nr
		// Llamadas x32 (nr con el bit 0x40000000): mismo arch, otra numeración; se saltarían la lista.
		{bpfJmp | bpfJge | bpfK, 0, 1, 0x40000000},
		{bpfRet | bpfK, 0, 0, seccompRetErrno | eperm},
		// clone3 lleva las banderas en memoria (no se pueden mirar): ENOSYS, y la libc usa clone.
		{bpfJmp | bpfJeq | bpfK, 0, 1, 435},
		{bpfRet | bpfK, 0, 0, seccompRetErrno | enosys},
		// clone con banderas de espacios de nombres: EPERM.
		{bpfJmp | bpfJeq | bpfK, 0, 4, 56},
		{bpfLd | bpfW | bpfAbs, 0, 0, 16}, // args[0] (32 bits bajos)
		{bpfJmp | bpfJset | bpfK, 0, 1, cloneNSMask},
		{bpfRet | bpfK, 0, 0, seccompRetErrno | eperm},
		{bpfLd | bpfW | bpfAbs, 0, 0, 0}, // nr otra vez
	}
	for i, nr := range deniedSyscalls {
		left := len(deniedSyscalls) - i
		// si coincide, saltar al "errno" (después de las comparaciones y del "allow")
		f = append(f, sockFilter{bpfJmp | bpfJeq | bpfK, uint8(left), 0, nr})
	}
	f = append(f, sockFilter{bpfRet | bpfK, 0, 0, seccompRetAllow})
	f = append(f, sockFilter{bpfRet | bpfK, 0, 0, seccompRetErrno | eperm})
	prog := sockFprog{len: uint16(len(f)), filter: &f[0]}
	if _, _, e := syscall.Syscall6(syscall.SYS_PRCTL, prSetNoNewPrivs, 1, 0, 0, 0, 0); e != 0 {
		return fmt.Errorf("no_new_privs: %v", e)
	}
	if _, _, e := syscall.Syscall(syscall.SYS_PRCTL, prSetSeccomp, seccompModeFilter, uintptr(unsafe.Pointer(&prog))); e != 0 {
		return fmt.Errorf("seccomp: %v", e)
	}
	return nil
}

// SandboxArgs: cómo relanzarse para ejecutar argv aislado con escritura sólo en project.
func SandboxArgs(self, project string, argv []string) []string {
	return SandboxArgsExtra(self, project, nil, nil, argv)
}

// SandboxArgsExtra: además, lectura en read y escritura en write (p. ej. las extensiones y su
// almacenamiento).
func SandboxArgsExtra(self, project string, read, write, argv []string) []string {
	out := []string{self, "sandbox-exec", "--project", project}
	for _, r := range read {
		out = append(out, "--read", r)
	}
	for _, w := range write {
		out = append(out, "--write", w)
	}
	return append(append(out, "--"), argv...)
}

// SandboxMain atiende "colabide-go sandbox-exec --project P -- prog args…" (no vuelve si va bien).
func SandboxMain(args []string) error {
	var project string
	var extraRead, extraWrite []string
	for len(args) > 0 && args[0] != "--" {
		if len(args) > 1 {
			switch args[0] {
			case "--project":
				project = args[1]
				args = args[2:]
				continue
			case "--read":
				extraRead = append(extraRead, args[1])
				args = args[2:]
				continue
			case "--write":
				extraWrite = append(extraWrite, args[1])
				args = args[2:]
				continue
			}
		}
		args = args[1:]
	}
	if len(args) < 2 || project == "" {
		return errors.New("uso: sandbox-exec --project DIR -- programa [args]")
	}
	argv := args[1:]
	home, _ := os.UserHomeDir()
	read := []string{"/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/opt", "/proc", "/sys", "/dev", "/run", "/var/lib", "/nix"}
	// Herramientas instaladas en el home (nvm, cargo, go…), pero no el resto del home.
	for _, d := range []string{".nvm", ".cargo/bin", ".rustup", "go/bin", "go/pkg/mod", ".local/bin", ".local/lib", ".local/share/pnpm", ".bun", ".deno", ".pyenv", ".opencode/bin"} {
		read = append(read, filepath.Join(home, d))
	}
	read = append(read, extraRead...)
	write := []string{project, os.TempDir(), "/dev/null", "/dev/tty", "/dev/pts", "/dev/ptmx", "/dev/zero", "/dev/urandom"}
	write = append(write, extraWrite...)
	if err := Landlock(read, write); err != nil {
		return err
	}
	if err := Seccomp(); err != nil {
		return err
	}
	prog := argv[0]
	if !strings.Contains(prog, "/") {
		for _, dir := range strings.Split(os.Getenv("PATH"), ":") {
			if c := filepath.Join(dir, prog); fileIsExec(c) {
				prog = c
				break
			}
		}
	}
	env := append(SafeEnv(), "COLABIDE_SANDBOX=1")
	// El host de extensiones de VS Code necesita las suyas (las pone colabide-go, nunca el usuario:
	// exthost.Start quita las VSCODE_* heredadas antes de añadir las propias).
	for _, kv := range os.Environ() {
		if strings.HasPrefix(kv, "VSCODE_") || strings.HasPrefix(kv, "UV_THREADPOOL_SIZE=") {
			env = append(env, kv)
		}
	}
	return syscall.Exec(prog, argv, env)
}

func fileIsExec(p string) bool {
	st, err := os.Stat(p)
	return err == nil && !st.IsDir() && st.Mode()&0o111 != 0
}
