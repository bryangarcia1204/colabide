package session

import (
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"time"
)

// Estado en disco (~/.colabide/<instancia>/rooms.json, 0600): la sala propia con
// sus invitados y permisos, y la sala remota con su política firmada. Así un
// reinicio no deja fuera a nadie (y las transferencias pueden reanudarse).

type savedGuest struct {
	Fingerprint   string    `json:"fingerprint"`
	Alias         string    `json:"alias"`
	Addr          string    `json:"addr"`
	Perms         []string  `json:"perms"`
	PolicyVersion uint64    `json:"policy_version"`
	JoinedAt      time.Time `json:"joined_at"`
	LastSeen      time.Time `json:"last_seen,omitempty"`
}

type savedRoom struct {
	ID              string               `json:"id"`
	Folder          string               `json:"folder"`
	HostFingerprint string               `json:"host_fingerprint"`
	HostAddr        string               `json:"host_addr"`
	AutoApprove     bool                 `json:"auto_approve"`
	Guests          []savedGuest         `json:"guests"`
	Banned          map[string]time.Time `json:"banned,omitempty"`
}

type savedState struct {
	Hosted *savedRoom  `json:"hosted,omitempty"`
	Joined *RemoteRoom `json:"joined,omitempty"`
}

// Save escribe el estado de forma atómica (archivo temporal + rename).
func (m *Manager) Save(path string) error {
	var st savedState
	if r := m.Hosted(); r != nil {
		sr := &savedRoom{ID: r.ID, Folder: r.Folder, HostFingerprint: r.HostFingerprint, HostAddr: r.HostAddr, AutoApprove: r.AutoApprove}
		for _, g := range r.Guests() {
			sr.Guests = append(sr.Guests, savedGuest{g.Fingerprint, g.Alias, g.Addr, g.PermNames, g.PolicyVersion, g.JoinedAt, g.LastSeen})
		}
		r.mu.RLock()
		if len(r.banned) > 0 {
			sr.Banned = map[string]time.Time{}
			for k, v := range r.banned {
				sr.Banned[k] = v
			}
		}
		r.mu.RUnlock()
		st.Hosted = sr
	}
	if j, err := m.Joined(); err == nil {
		st.Joined = &j
	}
	b, err := json.MarshalIndent(st, "", "  ")
	if err != nil {
		return err
	}
	tmp := path + ".tmp"
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return err
	}
	if err := os.WriteFile(tmp, b, 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, path)
}

// Load restaura el estado guardado. Sin archivo no es un error.
func (m *Manager) Load(path string) error {
	b, err := os.ReadFile(path)
	if errors.Is(err, os.ErrNotExist) {
		return nil
	}
	if err != nil {
		return err
	}
	var st savedState
	if err := json.Unmarshal(b, &st); err != nil {
		return err
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	if sr := st.Hosted; sr != nil {
		r := &Room{ID: sr.ID, Folder: sr.Folder, HostFingerprint: sr.HostFingerprint, HostAddr: sr.HostAddr,
			AutoApprove: sr.AutoApprove, guests: map[string]*Guest{}, pending: map[string]JoinRequest{}, banned: map[string]time.Time{}}
		for k, v := range sr.Banned {
			r.banned[k] = v
		}
		for _, g := range sr.Guests {
			p, err := ParsePerms(g.Perms)
			if err != nil {
				return err
			}
			r.guests[key(g.Fingerprint)] = &Guest{Fingerprint: key(g.Fingerprint), Alias: g.Alias, Addr: g.Addr,
				Perms: p, PolicyVersion: g.PolicyVersion, JoinedAt: g.JoinedAt, LastSeen: g.LastSeen}
		}
		m.hosted = r
	}
	if j := st.Joined; j != nil {
		p, err := ParsePerms(j.Policy.Perms)
		if err != nil {
			return err
		}
		j.Perms = p
		m.joined = j
	}
	return nil
}
