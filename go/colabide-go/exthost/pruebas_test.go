package exthost

import "testing"

// En la versión final (sin -tags pruebas) EXTHOST_DEBUG no activa nada; con pruebas, sí.
func TestDepuracionSoloEnPruebas(t *testing.T) {
	t.Setenv("EXTHOST_DEBUG", "1")
	if got := debugEnv("EXTHOST_DEBUG"); got != pruebasOn {
		t.Fatalf("debugEnv = %v con pruebas=%v", got, pruebasOn)
	}
}
