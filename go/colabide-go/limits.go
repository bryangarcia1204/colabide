package main

import (
	"strconv"
	"strings"
)

// maxGuestFile: tamaño máximo de un archivo que un invitado manda al anfitrión
// (COLABIDE_MAX_GUEST_FILE_MB; por defecto 4 GiB).
func maxGuestFile() uint64 {
	if v, err := strconv.ParseUint(testEnv("COLABIDE_MAX_GUEST_FILE_MB"), 10, 64); err == nil && v > 0 {
		return v << 20
	}
	return 4 << 30
}

// hostOfJoined: huella del anfitrión de la sala en la que estoy como invitado ("" si ninguna).
func (a *App) hostOfJoined() string {
	if j, err := a.rooms.Joined(); err == nil {
		return strings.ToUpper(j.HostFingerprint)
	}
	return ""
}
