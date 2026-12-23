package main

import (
	"encoding/json"
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

func mustTill(t *testing.T, dir, node string) *till {
	t.Helper()
	tl, err := openTill(dir, node, "c0de")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { tl.journal.Close() })
	return tl
}

func ringTimes(t *testing.T, tl *till, n int) {
	t.Helper()
	for i := 0; i < n; i++ {
		if err := tl.ring(time.Unix(1_800_000_000+int64(i), 0)); err != nil {
			t.Fatal(err)
		}
	}
}

func TestATillOnAnotherNodeKeepsTheSalesItsJournalHolds(t *testing.T) {
	dir := t.TempDir()
	ringTimes(t, mustTill(t, dir, "node-2"), 3)
	// The move carries the volume: the same directory, a new node.
	moved := mustTill(t, dir, "node-1")
	ringTimes(t, moved, 2)
	got := moved.takings()
	want := Takings{Node: "node-1", Instance: "c0de", Sales: 5, Runs: []Run{
		{Node: "node-2", First: 1, Last: 3},
		{Node: "node-1", First: 4, Last: 5},
	}}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("got %+v, want %+v", got, want)
	}
	text := got.text()
	for _, line := range []string{
		"till on node-1 #c0de: 5 sales in its journal",
		"  sales 1-3 rung up on node-2",
		"  sales 4-5 rung up on node-1",
	} {
		if !strings.Contains(text, line+"\n") {
			t.Errorf("%q is missing %q", text, line)
		}
	}
}

func TestATornLastLineIsCutOffNotCounted(t *testing.T) {
	dir := t.TempDir()
	ringTimes(t, mustTill(t, dir, "node-2"), 2)
	path := filepath.Join(dir, "journal")
	journal, err := os.OpenFile(path, os.O_APPEND|os.O_WRONLY, 0)
	if err != nil {
		t.Fatal(err)
	}
	journal.WriteString("3 node-2 18")
	journal.Close()

	reopened := mustTill(t, dir, "node-2")
	if got := reopened.takings().Sales; got != 2 {
		t.Fatalf("a torn line counted: %d sales", got)
	}
	ringTimes(t, reopened, 1)
	data, _ := os.ReadFile(path)
	if lines := strings.Split(strings.TrimSuffix(string(data), "\n"), "\n"); len(lines) != 3 || !strings.HasPrefix(lines[2], "3 node-2 ") {
		t.Errorf("the journal after the cut: %q", data)
	}
}

func TestAJournalWithAGapIsRefused(t *testing.T) {
	dir := t.TempDir()
	os.WriteFile(filepath.Join(dir, "journal"), []byte("1 node-1 1\n3 node-1 2\n"), 0o644)
	if _, err := openTill(dir, "node-1", "c0de"); err == nil || !strings.Contains(err.Error(), "holds sale 3") {
		t.Errorf("got %v", err)
	}
}

func TestTheTillAnswersJSONWhenAsked(t *testing.T) {
	tl := mustTill(t, t.TempDir(), "node-3")
	ringTimes(t, tl, 1)
	response := get(t, tl.routes(), "/", "application/json")
	if response.Code != http.StatusOK {
		t.Fatalf("status %d", response.Code)
	}
	var takings Takings
	if err := json.Unmarshal(response.Body.Bytes(), &takings); err != nil {
		t.Fatal(err)
	}
	if takings.Node != "node-3" || takings.Sales != 1 || len(takings.Runs) != 1 {
		t.Errorf("got %+v", takings)
	}
	if text := get(t, tl.routes(), "/", "").Body.String(); !strings.Contains(text, "  sale 1 rung up on node-3\n") {
		t.Errorf("got %q", text)
	}
}

func TestTheTillNamesItsNodeForAShellVariable(t *testing.T) {
	tl := mustTill(t, t.TempDir(), "rb-1a2b-2")
	if got := get(t, tl.routes(), "/node", "").Body.String(); got != "rb-1a2b-2\n" {
		t.Errorf("got %q", got)
	}
}
