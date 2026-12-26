//go:build linux

// Package term: terminales reales (PTY) para ColabIDE. Sin dependencias: /dev/ptmx y ioctl.
package term

import (
	"fmt"
	"os"
	"os/exec"
	"strconv"
	"syscall"
	"unsafe"
)

const (
	tiocsptlck = 0x40045431
	tiocgptn   = 0x80045430
	tiocswinsz = 0x5414
)

type winsize struct{ Rows, Cols, X, Y uint16 }

func ioctl(fd uintptr, req uintptr, arg unsafe.Pointer) error {
	if _, _, e := syscall.Syscall(syscall.SYS_IOCTL, fd, req, uintptr(arg)); e != 0 {
		return e
	}
	return nil
}

// openPTY devuelve (maestro, esclavo).
func openPTY() (*os.File, *os.File, error) {
	m, err := os.OpenFile("/dev/ptmx", os.O_RDWR|syscall.O_NOCTTY|syscall.O_CLOEXEC, 0)
	if err != nil {
		return nil, nil, err
	}
	var unlock int32
	if err := ioctl(m.Fd(), tiocsptlck, unsafe.Pointer(&unlock)); err != nil {
		m.Close()
		return nil, nil, fmt.Errorf("desbloquear pty: %w", err)
	}
	var n uint32
	if err := ioctl(m.Fd(), tiocgptn, unsafe.Pointer(&n)); err != nil {
		m.Close()
		return nil, nil, fmt.Errorf("número de pty: %w", err)
	}
	s, err := os.OpenFile("/dev/pts/"+strconv.Itoa(int(n)), os.O_RDWR|syscall.O_NOCTTY, 0)
	if err != nil {
		m.Close()
		return nil, nil, err
	}
	return m, s, nil
}

func setSize(f *os.File, cols, rows int) error {
	if cols < 2 || rows < 1 {
		return nil
	}
	ws := winsize{Rows: uint16(rows), Cols: uint16(cols)}
	return ioctl(f.Fd(), tiocswinsz, unsafe.Pointer(&ws))
}

// PTY: un proceso con su terminal.
type PTY struct {
	Master *os.File
	Cmd    *exec.Cmd
}

// Start lanza cmd con una terminal nueva como sesión y terminal de control.
func Start(cmd *exec.Cmd, cols, rows int) (*PTY, error) {
	m, s, err := openPTY()
	if err != nil {
		return nil, err
	}
	defer s.Close()
	_ = setSize(m, cols, rows)
	cmd.Stdin, cmd.Stdout, cmd.Stderr = s, s, s
	if cmd.SysProcAttr == nil {
		cmd.SysProcAttr = &syscall.SysProcAttr{}
	}
	cmd.SysProcAttr.Setsid = true
	cmd.SysProcAttr.Setctty = true
	cmd.SysProcAttr.Ctty = 0
	if err := cmd.Start(); err != nil {
		m.Close()
		return nil, err
	}
	return &PTY{Master: m, Cmd: cmd}, nil
}

func (p *PTY) Resize(cols, rows int) error { return setSize(p.Master, cols, rows) }
