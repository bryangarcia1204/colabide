//go:build windows

package exthost

import "os/exec"

func setProcAttr(c *exec.Cmd) {}

func killGroup(c *exec.Cmd) {
	if c != nil && c.Process != nil {
		_ = c.Process.Kill()
	}
}
