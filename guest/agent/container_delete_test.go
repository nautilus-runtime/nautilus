package main

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestDeleteStopped(t *testing.T) {
	for _, tc := range []struct {
		events, want string
		failFirst    bool
	}{
		{"populated 0", "delete cid", false},
		{"populated 1", "delete --force cid", false},
		{"frozen 0", "delete --force cid", false},
		{"populated 0", "delete cid,delete --force cid", true},
	} {
		root := t.TempDir()
		if err := os.Mkdir(filepath.Join(root, "cid"), 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(root, "cid", "cgroup.events"), []byte(tc.events), 0600); err != nil {
			t.Fatal(err)
		}
		var calls []string
		err := deleteStopped(root, "cid", func(args ...string) error {
			calls = append(calls, strings.Join(args, " "))
			if tc.failFirst && len(calls) == 1 {
				return errors.New("interrupted")
			}
			return nil
		})
		if err != nil || strings.Join(calls, ",") != tc.want {
			t.Fatalf("%v: calls %v, err %v", tc, calls, err)
		}
	}
}

func TestDeleteWaitsForRuntimeIO(t *testing.T) {
	root := t.TempDir()
	if err := os.WriteFile(filepath.Join(root, "cgroup.events"), []byte("populated 0\n"), 0600); err != nil {
		t.Fatal(err)
	}
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	defer r.Close()
	defer w.Close()
	started := make(chan struct{})
	done := make(chan error, 1)
	go func() {
		done <- deleteStopped(root, ".", func(...string) error {
			close(started)
			_, err := r.Read(make([]byte, 1))
			return err
		})
	}()
	<-started
	select {
	case err := <-done:
		t.Fatalf("returned before delete completed: %v", err)
	default:
	}
	if _, err := w.Write([]byte{1}); err != nil {
		t.Fatal(err)
	}
	if err := <-done; err != nil {
		t.Fatal(err)
	}
}
