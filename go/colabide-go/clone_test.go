package main

import "testing"

func TestCloneURLOK(t *testing.T) {
	for u, want := range map[string]bool{
		"https://github.com/a/b.git": true,
		"git@github.com:a/b.git":     true,
		"ssh://git@host/a":           true,
		"/home/ana/repo":             false,
		"file:///x":                  false,
		"ext::sh -c x":               false,
		"--upload-pack=x":            false,
		"../repo":                    false,
		"C:\\repo":                   false,
	} {
		if got := cloneURLOK(u); got != want {
			t.Errorf("%q: %v", u, got)
		}
	}
}
