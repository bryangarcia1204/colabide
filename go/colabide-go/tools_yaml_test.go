package main

import "testing"

func TestJSONaYAMLRespetaNumerosYOrden(t *testing.T) {
	r, _ := toolJSON(`{"z":1,"a":[1,2.5,"3"],"b":true,"c":null,"d":{"y":1e3}}`, "to_yaml")
	got, _ := r["out"].(string)
	want := "z: 1\na:\n    - 1\n    - 2.5\n    - \"3\"\nb: true\nc: null\nd:\n    y: 1e3\n"
	if got != want {
		t.Fatalf("YAML:\n%s\nquería:\n%s", got, want)
	}
	if r2, _ := toolJSON(`{"a":`, "to_yaml"); r2["error"] == nil {
		t.Fatal("JSON roto debe dar error")
	}
}
