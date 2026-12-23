package main

import (
	"bytes"
	"encoding/binary"
	"encoding/json"
	"strings"
	"testing"
)

type frameWriter struct {
	bytes.Buffer
	writes int
}

func (w *frameWriter) Write(p []byte) (int, error) {
	w.writes++
	return w.Buffer.Write(p)
}

func TestFrameBoundary(t *testing.T) {
	for _, size := range []int{0, 4094, 4095, 1 << 19} {
		s := strings.Repeat("x", size)
		var w frameWriter
		if err := writeFrame(&w, s); err != nil {
			t.Fatal(err)
		}
		data, _ := json.Marshal(s)
		if int(binary.BigEndian.Uint32(w.Bytes())) != len(data) || !bytes.Equal(w.Bytes()[4:], data) {
			t.Fatal("wire format changed")
		}
		if len(data) <= 4096 && w.writes != 1 {
			t.Fatal("split small frame")
		}
	}
}
