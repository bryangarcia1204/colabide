package exthost

// SetUserSetting cambia un ajuste de usuario desde el IDE (overlay de Ajustes) y se lo pasa en
// caliente a las extensiones ($acceptConfigurationChanged). val == nil lo quita: vuelve a
// valer el de por defecto de la extensión. No llama a Bridge.SetSetting: quien llama ya lo
// guardó en disco.
func (m *Main) SetUserSetting(key string, val any) {
	m.mu.Lock()
	if val == nil {
		delete(m.user, key)
	} else {
		m.user[key] = val
	}
	m.mu.Unlock()
	m.h.R.Notify("ExtHostConfiguration", "$acceptConfigurationChanged", m.configData(), map[string]any{"keys": []string{key}, "overrides": []any{}})
}
