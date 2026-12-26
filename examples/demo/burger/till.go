package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"
)

// The till is the tour's stateful app: it rings up a sale every second and
// appends each one to a journal on its volume, synced before the next, so
// the journal is the till's whole memory. Each sale records the node that
// rang it up, so after a move the till can say which sales came with it.
//
//	burger till   rings up sales into $TILL_DIR/journal (default /data)
//
// GET / answers how many sales the journal holds and which node rang up
// each run of them; `Accept: application/json` gets the same as JSON.
// GET /node answers the node's name alone, for a shell variable.

// Sale is one line of the journal: `NUMBER NODE UNIX_SECONDS`.
type Sale struct {
	Number int    `json:"number"`
	Node   string `json:"node"`
	Unix   int64  `json:"unix"`
}

// Run is consecutive sales one node rang up.
type Run struct {
	Node  string `json:"node"`
	First int    `json:"first"`
	Last  int    `json:"last"`
}

// Takings is what GET / answers: where the till runs now and what its
// journal holds.
type Takings struct {
	Node     string `json:"node"`
	Instance string `json:"instance"`
	Sales    int    `json:"sales"`
	Runs     []Run  `json:"runs"`
}

type till struct {
	node, instance string
	mu             sync.Mutex
	journal        *os.File
	sales          []Sale
	metrics        *metrics
}

// openTill reads the journal in dir, creating it if it isn't there. A last
// line the previous instance didn't finish writing is cut off: it was never
// synced, so it was never a sale.
func openTill(dir, node, instance string) (*till, error) {
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return nil, err
	}
	path := filepath.Join(dir, "journal")
	journal, err := os.OpenFile(path, os.O_RDWR|os.O_CREATE, 0o644)
	if err != nil {
		return nil, err
	}
	sales, kept, err := readJournal(journal)
	if err != nil {
		journal.Close()
		return nil, fmt.Errorf("reading %s: %w", path, err)
	}
	if err := journal.Truncate(kept); err != nil {
		journal.Close()
		return nil, err
	}
	if _, err := journal.Seek(kept, io.SeekStart); err != nil {
		journal.Close()
		return nil, err
	}
	// The journal's own directory entry must survive a crash too.
	if directory, err := os.Open(dir); err == nil {
		directory.Sync()
		directory.Close()
	}
	return &till{node: node, instance: instance, journal: journal, sales: sales, metrics: newMetrics()}, nil
}

// readJournal parses every complete line, and says how many bytes they
// take, so a torn last line can be cut off.
func readJournal(r io.Reader) ([]Sale, int64, error) {
	var sales []Sale
	var kept int64
	reader := bufio.NewReader(r)
	for {
		line, err := reader.ReadBytes('\n')
		if err == io.EOF {
			return sales, kept, nil
		}
		if err != nil {
			return nil, 0, err
		}
		sale, err := parseSale(string(bytes.TrimSuffix(line, []byte("\n"))))
		if err != nil {
			return nil, 0, fmt.Errorf("line %d: %w", len(sales)+1, err)
		}
		if sale.Number != len(sales)+1 {
			return nil, 0, fmt.Errorf("line %d holds sale %d", len(sales)+1, sale.Number)
		}
		sales = append(sales, sale)
		kept += int64(len(line))
	}
}

func parseSale(line string) (Sale, error) {
	fields := strings.Fields(line)
	if len(fields) != 3 {
		return Sale{}, fmt.Errorf("want NUMBER NODE UNIX_SECONDS, got %q", line)
	}
	number, err := strconv.Atoi(fields[0])
	if err != nil {
		return Sale{}, err
	}
	unix, err := strconv.ParseInt(fields[2], 10, 64)
	if err != nil {
		return Sale{}, err
	}
	return Sale{Number: number, Node: fields[1], Unix: unix}, nil
}

// ring appends the next sale and syncs it before counting it.
func (t *till) ring(now time.Time) error {
	t.mu.Lock()
	defer t.mu.Unlock()
	sale := Sale{Number: len(t.sales) + 1, Node: t.node, Unix: now.Unix()}
	if _, err := fmt.Fprintf(t.journal, "%d %s %d\n", sale.Number, sale.Node, sale.Unix); err != nil {
		return err
	}
	if err := t.journal.Sync(); err != nil {
		return err
	}
	t.sales = append(t.sales, sale)
	return nil
}

func (t *till) takings() Takings {
	t.mu.Lock()
	defer t.mu.Unlock()
	takings := Takings{Node: t.node, Instance: t.instance, Sales: len(t.sales), Runs: []Run{}}
	for _, sale := range t.sales {
		last := len(takings.Runs) - 1
		if last >= 0 && takings.Runs[last].Node == sale.Node {
			takings.Runs[last].Last = sale.Number
			continue
		}
		takings.Runs = append(takings.Runs, Run{Node: sale.Node, First: sale.Number, Last: sale.Number})
	}
	return takings
}

// text is GET / for a terminal: a line for the till, then one per run.
func (k Takings) text() string {
	var b strings.Builder
	fmt.Fprintf(&b, "till on %s #%s: %d sales in its journal\n", k.Node, k.Instance, k.Sales)
	for _, run := range k.Runs {
		if run.First == run.Last {
			fmt.Fprintf(&b, "  sale %d rung up on %s\n", run.First, run.Node)
		} else {
			fmt.Fprintf(&b, "  sales %d-%d rung up on %s\n", run.First, run.Last, run.Node)
		}
	}
	return b.String()
}

func (t *till) routes() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("GET /{$}", func(w http.ResponseWriter, r *http.Request) {
		takings := t.takings()
		if strings.Contains(r.Header.Get("Accept"), "application/json") {
			w.Header().Set("Content-Type", "application/json")
			json.NewEncoder(w).Encode(takings)
			return
		}
		w.Header().Set("Content-Type", "text/plain; charset=utf-8")
		fmt.Fprint(w, takings.text())
	})
	mux.HandleFunc("GET /node", func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "text/plain; charset=utf-8")
		fmt.Fprintln(w, t.node)
	})
	mux.HandleFunc("GET /healthz", func(w http.ResponseWriter, _ *http.Request) {
		fmt.Fprintln(w, "ok")
	})
	mux.HandleFunc("GET /metrics", t.metrics.serve)
	return t.metrics.wrap(mux)
}

// keepRinging rings up a sale a second until ctx ends. A sale it can't
// sync isn't counted, and the till stops: a journal that can't be written
// is no till.
func (t *till) keepRinging(ctx context.Context) error {
	tick := time.NewTicker(time.Second)
	defer tick.Stop()
	for {
		select {
		case <-ctx.Done():
			return nil
		case now := <-tick.C:
			if err := t.ring(now); err != nil {
				return err
			}
		}
	}
}
