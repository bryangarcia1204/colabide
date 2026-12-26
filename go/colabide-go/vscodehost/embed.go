// Package vscodehost lleva dentro el host de Node para extensiones de VS Code (host.js).
package vscodehost

import _ "embed"

//go:embed host.js
var Script []byte
