package main

// colabide completion bash|zsh|fish: autocompletado de la CLI.
//
//	source <(colabide completion bash)          # en ~/.bashrc
//	colabide completion zsh > ~/.zfunc/_colabide # con fpath+=(~/.zfunc) antes de compinit
//	colabide completion fish > ~/.config/fish/completions/colabide.fish
//
// Lo dinámico (huellas de invitados, nombres en cuarentena, extensiones) lo pide el propio
// script a "colabide __complete <qué>", que habla con colabide-go si está arrancado.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"time"

	"colabide/go/ipc"
)

// Árbol de órdenes: lo usan los tres shells (y la prueba).
var completionTree = map[string][]string{
	"":            {"status", "peers", "room", "send", "quarantine", "open", "ext", "mcp", "call", "completion"},
	"room":        {"create", "invite", "join", "requests", "approve", "deny", "guests", "perms", "kick"},
	"quarantine":  {"list", "release", "delete", "scan"},
	"ext":         {"list", "install", "remove"},
	"mcp":         {"serve", "install", "list", "tools", "call"},
	"mcp install": {"claude", "opencode", "all"},
	"completion":  {"bash", "zsh", "fish"},
}

var permNames = []string{"read", "write", "execute", "terminal", "git.commit", "git.push", "git.pull", "chat",
	"audio", "video", "file.send", "file.receive", "net", "admin", "containers", "none"}

func completionScript(shell string) (string, error) {
	w := func(k string) string { return strings.Join(completionTree[k], " ") }
	r := strings.NewReplacer(
		"@TOP@", w(""), "@ROOM@", w("room"), "@QUAR@", w("quarantine"), "@EXT@", w("ext"), "@MCP@", w("mcp"),
		"@MCPI@", w("mcp install"), "@COMP@", w("completion"), "@PERMS@", strings.Join(permNames, " "))
	switch shell {
	case "bash":
		return r.Replace(bashCompletion), nil
	case "zsh":
		return r.Replace(zshCompletion), nil
	case "fish":
		var b strings.Builder
		b.WriteString("# colabide: autocompletado para fish\ncomplete -c colabide -f\n")
		b.WriteString("complete -c colabide -o instance -r -d 'instancia de colabide-go'\n")
		for _, c := range completionTree[""] {
			fmt.Fprintf(&b, "complete -c colabide -n __fish_use_subcommand -a %s\n", c)
		}
		for _, k := range []string{"room", "quarantine", "ext", "mcp", "completion"} {
			for _, c := range completionTree[k] {
				fmt.Fprintf(&b, "complete -c colabide -n '__fish_seen_subcommand_from %s; and not __fish_seen_subcommand_from %s' -a %s\n",
					k, strings.Join(completionTree[k], " "), c)
			}
		}
		b.WriteString(r.Replace(fishDynamic))
		return b.String(), nil
	}
	return "", errors.New("uso: colabide completion bash|zsh|fish")
}

const bashCompletion = `# colabide: autocompletado para bash
_colabide() {
    local cur="${COMP_WORDS[COMP_CWORD]}"
    local i=1 inst=() a=() w
    while [ $i -lt $COMP_CWORD ]; do
        w="${COMP_WORDS[$i]}"
        if [ "$w" = -instance ]; then inst=(-instance "${COMP_WORDS[$((i+1))]}"); i=$((i+2)); continue; fi
        a+=("$w"); i=$((i+1))
    done
    local list=""
    case "${a[*]}" in
        "") list="@TOP@ -instance" ;;
        room) list="@ROOM@" ;;
        quarantine) list="@QUAR@" ;;
        ext) list="@EXT@" ;;
        mcp) list="@MCP@" ;;
        "mcp install") list="@MCPI@" ;;
        completion) list="@COMP@" ;;
        "room perms"|"room kick") list="$(colabide "${inst[@]}" __complete guests 2>/dev/null)" ;;
        "room perms "*)
            local pre=""
            [ "${cur%,*}" != "$cur" ] && pre="${cur%,*},"
            COMPREPLY=($(compgen -P "$pre" -W "@PERMS@" -- "${cur##*,}"))
            return ;;
        "room approve"|"room deny") list="$(colabide "${inst[@]}" __complete requests 2>/dev/null)" ;;
        "quarantine release"|"quarantine delete"|"quarantine scan") list="$(colabide "${inst[@]}" __complete quarantine 2>/dev/null)" ;;
        "ext remove") list="$(colabide "${inst[@]}" __complete ext 2>/dev/null)" ;;
        "mcp tools"|"mcp call") list="$(colabide "${inst[@]}" __complete mcp 2>/dev/null)" ;;
        send|open|"room create"|"ext install") COMPREPLY=($(compgen -f -- "$cur")); compopt -o filenames 2>/dev/null; return ;;
    esac
    COMPREPLY=($(compgen -W "$list" -- "$cur"))
}
complete -F _colabide colabide
`

const zshCompletion = `#compdef colabide
# colabide: autocompletado para zsh
_colabide() {
    local -a a; local w skip=0
    for w in "${(@)words[2,CURRENT-1]}"; do
        if (( skip )); then skip=0; continue; fi
        if [[ $w == -instance ]]; then skip=1; continue; fi
        a+=$w
    done
    case "$a" in
        "") compadd -- @TOP@ -instance ;;
        room) compadd -- @ROOM@ ;;
        quarantine) compadd -- @QUAR@ ;;
        ext) compadd -- @EXT@ ;;
        mcp) compadd -- @MCP@ ;;
        "mcp install") compadd -- @MCPI@ ;;
        completion) compadd -- @COMP@ ;;
        "room perms"|"room kick") compadd -- ${(f)"$(colabide __complete guests 2>/dev/null)"} ;;
        "room perms "*) _values -s , permisos @PERMS@ ;;
        "room approve"|"room deny") compadd -- ${(f)"$(colabide __complete requests 2>/dev/null)"} ;;
        "quarantine "*) compadd -- ${(f)"$(colabide __complete quarantine 2>/dev/null)"} ;;
        "ext remove") compadd -- ${(f)"$(colabide __complete ext 2>/dev/null)"} ;;
        "mcp tools"|"mcp call") compadd -- ${(f)"$(colabide __complete mcp 2>/dev/null)"} ;;
        send|open|"room create"|"ext install") _files ;;
    esac
}
compdef _colabide colabide 2>/dev/null || true
`

const fishDynamic = `complete -c colabide -n '__fish_seen_subcommand_from mcp; and __fish_seen_subcommand_from install' -a '@MCPI@'
complete -c colabide -n '__fish_seen_subcommand_from perms kick' -a '(colabide __complete guests 2>/dev/null)'
complete -c colabide -n '__fish_seen_subcommand_from approve deny' -a '(colabide __complete requests 2>/dev/null)'
complete -c colabide -n '__fish_seen_subcommand_from release delete scan' -a '(colabide __complete quarantine 2>/dev/null)'
complete -c colabide -n '__fish_seen_subcommand_from remove' -a '(colabide __complete ext 2>/dev/null)'
complete -c colabide -n '__fish_seen_subcommand_from tools call' -a '(colabide __complete mcp 2>/dev/null)'
complete -c colabide -n '__fish_seen_subcommand_from send open create' -F
`

// completeDynamic: valores vivos para el autocompletado (una línea cada uno). Sin colabide-go,
// nada: el autocompletado no debe dar errores ni hacer esperar.
func completeDynamic(sock, what string) error {
	src, ok := map[string][2]string{
		"guests":     {"room.guests", "fingerprint"},
		"requests":   {"room.requests", "request_id"},
		"quarantine": {"quarantine.list", "name"},
		"ext":        {"ext.list", "id"},
		"mcp":        {"mcp.servers", "name"},
	}[what]
	if !ok {
		return nil
	}
	c, err := ipc.Dial(sock)
	if err != nil {
		return nil
	}
	defer c.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 800*time.Millisecond)
	defer cancel()
	var raw json.RawMessage
	if c.Call(ctx, src[0], map[string]any{}, &raw) != nil {
		return nil
	}
	var list []map[string]any
	if json.Unmarshal(raw, &list) != nil {
		// ext.list / mcp.servers devuelven un objeto con la lista dentro
		var obj map[string]json.RawMessage
		if json.Unmarshal(raw, &obj) != nil {
			return nil
		}
		for _, v := range obj {
			var l []map[string]any
			if json.Unmarshal(v, &l) == nil {
				list = append(list, l...)
			}
		}
	}
	for _, it := range list {
		if v, ok := it[src[1]].(string); ok && v != "" {
			fmt.Println(v)
		}
	}
	return nil
}
