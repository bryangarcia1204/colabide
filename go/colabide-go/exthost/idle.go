package exthost

// Ayudas para el apagado por inactividad del host (lo decide el orquestador): ¿le interesa a
// alguna extensión activa un archivo abierto? ¿hay vistas web abiertas?

import "strings"

// Interested: ¿alguna extensión cargada atiende este archivo? Sí si algún proveedor de lenguaje
// registrado (hover, completado, formato…) lo cubre, o si una extensión activa se activó por su
// lenguaje (onLanguage:<id>).
func (m *Main) Interested(p string) bool {
	lang := m.LangOf(p)
	m.mu.Lock()
	for _, pr := range m.provs {
		for _, f := range pr.Selector {
			if f.match(p, lang) {
				m.mu.Unlock()
				return true
			}
		}
	}
	m.mu.Unlock()
	if m.h == nil || lang == "" {
		return false
	}
	active := map[string]bool{}
	for _, id := range m.h.Active() {
		active[strings.ToLower(id)] = true
	}
	for _, e := range m.h.opt.Exts {
		if !active[strings.ToLower(e.ID)] {
			continue
		}
		for _, ev := range e.ActivationEvents() {
			if ev == "onLanguage:"+lang {
				return true
			}
		}
	}
	return false
}

// OpenWebviews: vistas web abiertas (paneles, editores propios y vistas laterales).
func (m *Main) OpenWebviews() int {
	if m.wv == nil {
		return 0
	}
	m.wv.mu.Lock()
	defer m.wv.mu.Unlock()
	return len(m.wv.open)
}
