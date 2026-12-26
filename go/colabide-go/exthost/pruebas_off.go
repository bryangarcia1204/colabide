//go:build !pruebas

package exthost

// debugEnv: en la versión final no hay trazas de depuración que se activen desde el entorno.
func debugEnv(string) bool { return false }
