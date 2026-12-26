package main

import (
	"crypto/sha256"
	"io/fs"
	"os"
	"path/filepath"
	"strconv"
	"time"
)

// Carpetas que no se miran (pesadas o internas); el árbol del IDE tampoco las enseña enteras.
var watchSkip = map[string]bool{
	".git": true, "node_modules": true, "target": true, ".venv": true, "venv": true,
	"__pycache__": true, ".cache": true, "dist": true, "build": true, ".next": true,
}

// watchFiles: en el anfitrión, cada 2 s mira solo la fecha de las carpetas del proyecto
// (crear, borrar o renombrar un archivo cambia la de su carpeta). Si algo cambió fuera del
// IDE, la UI recarga el árbol y los invitados también. Sin dependencias ni hilos por carpeta.
func (a *App) watchFiles() {
	var last [32]byte
	lastFolder := ""
	for {
		time.Sleep(2 * time.Second)
		folder := a.projectFolder()
		if folder == "" {
			lastFolder = ""
			continue
		}
		sum, ok := dirStamp(folder)
		if !ok {
			continue
		}
		if folder != lastFolder {
			lastFolder, last = folder, sum
			continue
		}
		if sum != last {
			last = sum
			a.notify("files_changed", map[string]any{})
			go a.onFilesChanged()
		}
	}
}

// dirStamp: huella de (ruta, fecha) de todas las carpetas, con un tope para proyectos enormes.
func dirStamp(root string) ([32]byte, bool) {
	h := sha256.New()
	n := 0
	err := filepath.WalkDir(root, func(p string, d fs.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if !d.IsDir() {
			return nil
		}
		if p != root && watchSkip[d.Name()] {
			return filepath.SkipDir
		}
		if n++; n > 20000 {
			return filepath.SkipAll
		}
		if st, e := os.Lstat(p); e == nil {
			h.Write([]byte(p))
			h.Write([]byte(strconv.FormatInt(st.ModTime().UnixNano(), 10)))
		}
		return nil
	})
	var out [32]byte
	copy(out[:], h.Sum(nil))
	return out, err == nil
}
