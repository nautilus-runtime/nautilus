package main

import (
	"errors"
	"os"
	"path/filepath"
	"testing"
)

func controls(t *testing.T) string {
	t.Helper()
	dir := t.TempDir()
	for name, value := range map[string]string{
		"cpu.max": "50000 100000", "cpu.weight": "20", "memory.max": "134217728",
		"memory.current": "16777216", "cgroup.freeze": "0", "cgroup.events": "populated 1\nfrozen 1",
	} {
		if err := os.WriteFile(filepath.Join(dir, name), []byte(value), 0600); err != nil {
			t.Fatal(err)
		}
	}
	return dir
}

func checkControls(t *testing.T, dir, quota, weight, memory string) {
	t.Helper()
	for name, expected := range map[string]string{"cpu.max": quota, "cpu.weight": weight, "memory.max": memory, "cgroup.freeze": "0"} {
		actual, err := readControl(filepath.Join(dir, name))
		if err != nil || actual != expected {
			t.Fatalf("%s: expected %s, got %s (%v)", name, expected, actual, err)
		}
	}
}

func TestResizeControls(t *testing.T) {
	dir := controls(t)
	c := new(container)
	for _, patch := range []resizeLimits{{Quota: 999}, {Period: -1}, {Memory: -2}, {Shares: 1}} {
		if _, err := patch.plan(dir); err == nil {
			t.Fatalf("accepted %+v", patch)
		}
	}
	apply := func(patch resizeLimits, alive bool) error {
		changes, err := patch.plan(dir)
		if err != nil {
			t.Fatal(err)
		}
		return c.applyControls(dir, changes, func() bool { return alive })
	}
	patch := resizeLimits{Shares: 1024, Quota: 75000, Memory: 8 << 20}
	if err := apply(patch, true); !errors.Is(err, errMemoryBusy) {
		t.Fatal(err)
	}
	checkControls(t, dir, "50000 100000", "20", "134217728")
	patch.Memory = 192 << 20
	if err := apply(patch, false); err == nil {
		t.Fatal("accepted init exit")
	}
	checkControls(t, dir, "50000 100000", "20", "134217728")
	for i := 0; i < 2; i++ {
		if err := apply(patch, true); err != nil {
			t.Fatal(err)
		}
		checkControls(t, dir, "75000 100000", "100", "201326592")
	}
	if err := apply(resizeLimits{Period: 50000}, true); err != nil {
		t.Fatal(err)
	}
	checkControls(t, dir, "75000 50000", "100", "201326592")
	if err := apply(resizeLimits{Quota: -1, Memory: -1}, true); err != nil {
		t.Fatal(err)
	}
	checkControls(t, dir, "max 50000", "100", "max")
}

func TestRetryPartialResizeRollback(t *testing.T) {
	dir := controls(t)
	c := new(container)
	changes, err := (resizeLimits{Quota: 25000, Shares: 1024}).plan(dir)
	if err != nil {
		t.Fatal(err)
	}
	missing := filepath.Join(dir, "cpu.weight")
	if err := os.Remove(missing); err != nil {
		t.Fatal(err)
	}
	if err := c.applyControls(dir, changes, func() bool { return true }); err == nil || len(c.rollback) == 0 {
		t.Fatal("missing rollback record")
	}
	if err := os.WriteFile(missing, []byte("100"), 0600); err != nil {
		t.Fatal(err)
	}
	if err := c.restoreControls(); err != nil || len(c.rollback) != 0 {
		t.Fatalf("retry failed: %v", err)
	}
	checkControls(t, dir, "50000 100000", "20", "134217728")
}

func TestPodBudget(t *testing.T) {
	dir := controls(t)
	tx := new(controlTransaction)
	before := resizeLimits{Period: 100000, Quota: 50000, Memory: 128 << 20}
	for _, invalid := range []resizeLimits{{}, {Period: 100000, Quota: 50000, Memory: 12345}, {Period: 100000, Quota: 25000, Memory: 8 << 20}} {
		if tx.podLimits(dir, &invalid).OK {
			t.Fatal("accepted invalid Pod budget")
		}
		if result := tx.podLimits(dir, nil); !result.OK || *result.Limits != before {
			t.Fatalf("rollback: %+v", result)
		}
		checkControls(t, dir, "50000 100000", "20", "134217728")
	}
	after := resizeLimits{Period: 100000, Quota: 75000, Memory: 192 << 20}
	for _, target := range []*resizeLimits{&after, &after, nil} {
		if result := tx.podLimits(dir, target); !result.OK || *result.Limits != after {
			t.Fatalf("readback: %+v", result)
		}
		checkControls(t, dir, "75000 100000", "20", "201326592")
	}
}
