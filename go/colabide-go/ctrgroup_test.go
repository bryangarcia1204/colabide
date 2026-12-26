package main

import "testing"

func TestCtrFamilias(t *testing.T) {
	c := func(name, proj, wd, state string) ctrRow {
		l := map[string]string{}
		if proj != "" {
			l["com.docker.compose.project"] = proj
			l["com.docker.compose.project.working_dir"] = wd
		}
		return ctrRow{Name: name, State: state, labels: l}
	}
	rows := []ctrRow{
		c("sqlquest-pg", "", "", "running"), c("redis-service", "docker", "/srv/docker", "exited"),
		c("colabide-prueba-my", "", "", "running"), c("suelto", "", "", "running"),
		c("mysql-service", "docker", "/srv/docker", "running"), c("sqlquest-mysql", "", "", "exited"),
		c("colabide-prueba-pg", "", "", "running"), c("curso-app-service", "curso", "/srv/curso", "running"),
		{Name: "web", Pod: "tienda", labels: map[string]string{}},
	}
	ctrGroup(rows)
	got := []string{}
	for _, r := range rows {
		got = append(got, r.Group+"/"+r.Name)
	}
	want := []string{"colabide-prueba/colabide-prueba-my", "colabide-prueba/colabide-prueba-pg", "curso/curso-app-service",
		"docker/mysql-service", "docker/redis-service", "sqlquest/sqlquest-pg", "sqlquest/sqlquest-mysql", "tienda/web", "/suelto"}
	if len(got) != len(want) {
		t.Fatalf("%v", got)
	}
	for i := range want {
		if got[i] != want[i] {
			t.Fatalf("orden/familias:\n got %v\nwant %v", got, want)
		}
	}
	if rows[3].GroupInfo != "compose · /srv/docker" || rows[0].GroupInfo != "mismo prefijo de nombre" || rows[7].GroupInfo != "pod" {
		t.Errorf("info: %q %q %q", rows[3].GroupInfo, rows[0].GroupInfo, rows[7].GroupInfo)
	}
}
