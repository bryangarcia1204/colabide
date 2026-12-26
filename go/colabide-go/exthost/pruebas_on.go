//go:build pruebas

package exthost

import "os"

// debugEnv: trazas de depuración del host de extensiones. Sólo con -tags pruebas se leen del
// entorno; en la versión final (pruebas_off.go) no existen.
func debugEnv(k string) bool { return os.Getenv(k) != "" }
