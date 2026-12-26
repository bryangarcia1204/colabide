package quarantine

import (
	"os"
	"path/filepath"
	"testing"
)

func TestReleaseAndTraversal(t *testing.T) {
	dl := t.TempDir()
	q := filepath.Join(dl, Dir)
	if err := os.MkdirAll(q, 0o700); err != nil {
		t.Fatal(err)
	}
	_ = os.WriteFile(filepath.Join(q, "a.exe"), []byte("x"), 0o644)
	_ = os.WriteFile(filepath.Join(dl, "a.exe"), []byte("ya existe"), 0o644)
	s := New(dl)
	items, _ := s.List()
	if len(items) != 1 || items[0].Name != "a.exe" {
		t.Fatalf("lista: %+v", items)
	}
	dst, err := s.Release("a.exe")
	if err != nil || filepath.Base(dst) != "a (1).exe" {
		t.Fatalf("release: %v %s", err, dst)
	}
	for _, bad := range []string{"../a.exe", "..", "/etc/passwd", ""} {
		if _, err := s.Release(bad); err == nil {
			t.Fatalf("debería rechazar %q", bad)
		}
	}
}
