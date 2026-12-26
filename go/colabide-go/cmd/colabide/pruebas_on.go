//go:build pruebas

package main

import "os"

// testEnv: ganchos de pruebas (COLABIDE_*). Con -tags pruebas se leen del entorno; en la versión
// final (pruebas_off.go) no existen.
func testEnv(k string) string { return os.Getenv(k) }

// pruebasOn: subcomandos de depuración (call) y búsqueda de la UI en el repo o el PATH.
const pruebasOn = true
