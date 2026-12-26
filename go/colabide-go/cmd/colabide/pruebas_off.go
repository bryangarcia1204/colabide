//go:build !pruebas

package main

// testEnv: en la versión final no hay ganchos de pruebas: nadie puede redirigir la API de Claude,
// el motor de contenedores, kubectl, node… ni cambiar límites desde el entorno.
func testEnv(string) string { return "" }

// pruebasOn: subcomandos de depuración (call) y búsqueda de la UI en el repo o el PATH.
const pruebasOn = false
