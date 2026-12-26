package session

import (
	"testing"
	"time"
)

func TestPermsRoundTrip(t *testing.T) {
	p, err := ParsePerms([]string{"read", "write", "git.push"})
	if err != nil {
		t.Fatal(err)
	}
	if got := p.Names(); len(got) != 3 || got[0] != "read" || got[2] != "git.push" {
		t.Fatalf("nombres: %v", got)
	}
	if _, err := ParsePerms([]string{"root"}); err == nil {
		t.Fatal("debería rechazar un permiso desconocido")
	}
	if p, _ := ParsePerms([]string{"none"}); p != 0 {
		t.Fatal("none debe dejar sin permisos")
	}
}

func TestRoomAdmitRevokeKick(t *testing.T) {
	var m Manager
	r := m.Create(".", "aaaa", "127.0.0.1:1", false)
	g := r.Admit("bbbb", "invitado", "127.0.0.1:2", DefaultGuest)
	if g.PolicyVersion != 1 || !r.Allowed("BBBB", PermFileSend) {
		t.Fatalf("alta incorrecta: %+v", g)
	}
	if r.Allowed("bbbb", PermWrite) {
		t.Fatal("write no está en los permisos por defecto")
	}
	g, _ = r.SetPerms("bbbb", PermRead)
	if g.PolicyVersion != 2 || r.Allowed("bbbb", PermFileSend) {
		t.Fatal("la revocación no se aplicó")
	}
	g, _ = r.Remove("bbbb")
	if g.PolicyVersion != 3 || g.Perms != 0 || r.Allowed("bbbb", PermRead) {
		t.Fatal("la expulsión no se aplicó")
	}
	if !r.Allowed("AAAA", PermTerminal) {
		t.Fatal("el anfitrión puede todo")
	}
}

func TestSaveLoad(t *testing.T) {
	path := t.TempDir() + "/rooms.json"
	var m Manager
	r := m.Create("/p", "HOST", "h:1", true)
	r.Admit("g1", "uno", "g:2", DefaultGuest)
	r.SetPerms("g1", PermRead|PermWrite)
	m.SetJoined(RemoteRoom{ID: "x", HostAddr: "o:3", HostFingerprint: "otro", Policy: Policy{Perms: []string{"read", "file.send"}, Version: 4}})
	if err := m.Save(path); err != nil {
		t.Fatal(err)
	}
	var n Manager
	if err := n.Load(path); err != nil {
		t.Fatal(err)
	}
	h := n.Hosted()
	if h == nil || h.ID != r.ID || !h.AutoApprove || !h.Allowed("G1", PermWrite) || h.Allowed("g1", PermFileSend) {
		t.Fatalf("sala restaurada mal: %+v", h)
	}
	if g, _ := h.Guest("g1"); g.PolicyVersion != 2 {
		t.Fatalf("versión: %d", g.PolicyVersion)
	}
	j, err := n.Joined()
	if err != nil || j.Perms != PermRead|PermFileSend || j.Policy.Version != 4 {
		t.Fatalf("sala remota restaurada mal: %+v %v", j, err)
	}
	if err := (&Manager{}).Load(t.TempDir() + "/no-existe.json"); err != nil {
		t.Fatal("sin archivo no es error")
	}
}

func TestPolicyCheck(t *testing.T) {
	now := time.Now()
	r := (&Manager{}).Create(".", "HOST", "x", false)
	g := r.Admit("GUEST", "g", "y", DefaultGuest)
	p := r.PolicyFor(g, "KEY", now)
	if err := p.Check(r.ID, "host", "guest", now); err != nil {
		t.Fatal(err)
	}
	if p.Check(r.ID, "otro", "guest", now) == nil || p.Check(r.ID, "host", "otro", now) == nil {
		t.Fatal("debería rechazar huellas ajenas")
	}
	if p.Check(r.ID, "host", "guest", now.Add(PolicyTTL+time.Second)) == nil {
		t.Fatal("debería rechazar una política caducada")
	}
}

func TestCleanAlias(t *testing.T) {
	cases := map[string]string{
		"Ana":                               "Ana",
		"  Ana   López ":                    "Ana López",
		"Anfitrión":                         "invitado",
		"ΑNFITRIÓN":                         "invitado",
		"h\xe2\x80\x8bost":                  "invitado",
		"Аdmin":                             "invitado",
		"4dm1n":                             "invitado",
		"ｈｏｓｔ":                              "invitado",
		"\xe2\x80\xaeedi\xe2\x80\xacbaloc":  "edibaloc",
		"a\xcc\x81\xcc\x81\xcc\x81\xcc\x81": "a\xcc\x81",
		"":                                  "invitado",
		"<script>":                          "script",
	}
	for in, want := range cases {
		if got := CleanAlias(in); got != want {
			t.Errorf("CleanAlias(%q) = %q, quería %q", in, got, want)
		}
	}
}

func TestAliasRepetidoConLetrasParecidas(t *testing.T) {
	var m Manager
	r := m.Create(".", "aaaa", "127.0.0.1:1", false)
	r.Admit("b1", "Ana", "10.0.0.2:1", DefaultGuest)
	for _, fake := range []string{"АNA", "ana", "Ána", "A n a"} {
		g := r.Admit("x-"+fake, fake, "10.0.0.3:1", DefaultGuest)
		if AliasSkeleton(g.Alias) == "ana" {
			t.Errorf("%q entró como %q, igual que Ana", fake, g.Alias)
		}
	}
}

func TestKickVeta(t *testing.T) {
	var m Manager
	r := m.Create(".", "aaaa", "127.0.0.1:1", false)
	r.Admit("bbbb", "b", "192.168.1.9:4000", DefaultGuest)
	g, _ := r.Remove("bbbb")
	r.Ban(g.Fingerprint, g.Addr, BanTTL)
	if !r.Banned("BBBB", "1.2.3.4:5") {
		t.Fatal("la huella expulsada debía estar vetada")
	}
	if !r.Banned("cccc", "192.168.1.9:4001") {
		t.Fatal("su dirección debía estar vetada (huella nueva, misma máquina)")
	}
	if r.Banned("cccc", "192.168.1.10:1") {
		t.Fatal("otra dirección no debía estar vetada")
	}
	r.Ban("dddd", "[fe80::1]:9", -time.Second)
	if r.Banned("dddd", "[fe80::1]:9") {
		t.Fatal("el veto caducado debía desaparecer")
	}
	dir := t.TempDir()
	if err := m.Save(dir + "/rooms.json"); err != nil {
		t.Fatal(err)
	}
	var m2 Manager
	if err := m2.Load(dir + "/rooms.json"); err != nil {
		t.Fatal(err)
	}
	if !m2.Hosted().Banned("bbbb", "") {
		t.Fatal("el veto debía sobrevivir a un reinicio")
	}
}

func TestPendientesPorDireccion(t *testing.T) {
	var m Manager
	r := m.Create(".", "aaaa", "127.0.0.1:1", false)
	ok := 0
	for i := 0; i < 10; i++ {
		if r.AddPending(JoinRequest{RequestID: string(rune('a' + i)), Fingerprint: string(rune('A' + i)), Addr: "5.6.7.8:1", At: time.Now()}) {
			ok++
		}
	}
	if ok != maxPendingPerIP {
		t.Fatalf("desde una dirección entraron %d solicitudes, máximo %d", ok, maxPendingPerIP)
	}
	if !r.AddPending(JoinRequest{RequestID: "z", Fingerprint: "Z", Addr: "9.9.9.9:1", At: time.Now()}) {
		t.Fatal("otra dirección debía poder pedir")
	}
}

func TestInvitadoInactivoPideAprobacion(t *testing.T) {
	var m Manager
	r := m.Create(".", "aaaa", "127.0.0.1:1", false)
	r.Admit("bbbb", "b", "1.1.1.1:1", DefaultGuest)
	if r.Stale("bbbb", time.Now()) {
		t.Fatal("recién entrado no caduca")
	}
	if !r.Stale("bbbb", time.Now().Add(GuestIdleTTL+time.Hour)) {
		t.Fatal("tras GuestIdleTTL sin venir debía caducar")
	}
}
