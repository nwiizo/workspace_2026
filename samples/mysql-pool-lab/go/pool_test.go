package poollab

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"os"
	"runtime/trace"
	"slices"
	"strconv"
	"testing"
	"time"

	"github.com/go-sql-driver/mysql"
)

const (
	width   = 16
	rounds  = 100
	idQuery = "SELECT CAST(CONNECTION_ID() AS UNSIGNED)"
)

func openPool(t *testing.T, portName string, maxIdle int) *sql.DB {
	t.Helper()
	password := os.Getenv("POOL_PASSWORD")
	if password == "" {
		t.Skip("requires the lab Compose services")
	}
	port, err := strconv.ParseUint(os.Getenv(portName), 10, 16)
	if err != nil {
		t.Fatal(portName, err)
	}
	cfg := mysql.NewConfig()
	cfg.User, cfg.Passwd, cfg.DBName = "pool_lab", password, "pool_lab"
	cfg.Net, cfg.Addr = "tcp", fmt.Sprintf("127.0.0.1:%d", port)
	cfg.Timeout, cfg.ReadTimeout, cfg.WriteTimeout = 5*time.Second, 5*time.Second, 5*time.Second
	connector, err := mysql.NewConnector(cfg)
	if err != nil {
		t.Fatal(err)
	}
	db := sql.OpenDB(connector)
	t.Cleanup(func() {
		if err := db.Close(); err != nil {
			t.Error(err)
		}
	})
	db.SetMaxOpenConns(width)
	if maxIdle > 0 {
		db.SetMaxIdleConns(maxIdle)
	}
	return db
}

type observation struct {
	id             uint64
	acquire, query time.Duration
}

func request(t *testing.T, db *sql.DB) (*sql.Conn, observation) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 8*time.Second)
	defer cancel()
	ctx, task := trace.NewTask(ctx, "request")
	defer task.End()
	region := trace.StartRegion(ctx, "acquire")
	start := time.Now()
	conn, err := db.Conn(ctx)
	elapsed := time.Since(start)
	region.End()
	if err != nil {
		t.Fatal(err)
	}
	obs := observation{acquire: elapsed}
	region = trace.StartRegion(ctx, "query")
	start = time.Now()
	err = conn.QueryRowContext(ctx, idQuery).Scan(&obs.id)
	obs.query = time.Since(start)
	region.End()
	if err != nil {
		closeConn(t, conn)
		t.Fatal(err)
	}
	trace.Logf(ctx, "mysql", "id=%d acquire_us=%d query_us=%d", obs.id, obs.acquire.Microseconds(), obs.query.Microseconds())
	return conn, obs
}

func closeConn(t *testing.T, conn *sql.Conn) {
	t.Helper()
	if err := conn.Close(); err != nil {
		t.Fatal(err)
	}
}

func report(t *testing.T, phase string, samples []time.Duration) {
	slices.Sort(samples)
	n := len(samples)
	percentile := func(p int) int64 { return samples[(n*p+99)/100-1].Microseconds() }
	t.Logf("%s calls=%d p50_us=%d p95_us=%d p99_us=%d", phase, n, percentile(50), percentile(95), percentile(99))
}

func TestBursts(t *testing.T) {
	for _, tc := range []struct {
		name             string
		configured, kept int
	}{
		{"default", 0, 2}, {"ten", 10, 10}, {"all", width, width},
	} {
		t.Run(tc.name, func(t *testing.T) {
			db := openPool(t, "DB_PORT", tc.configured)
			ids := map[uint64]bool{}
			var acquire, query []time.Duration
			for range rounds {
				var held []*sql.Conn
				for range width {
					conn, obs := request(t, db)
					held = append(held, conn)
					ids[obs.id] = true
					acquire = append(acquire, obs.acquire)
					query = append(query, obs.query)
				}
				for _, conn := range held {
					closeConn(t, conn)
				}
			}
			report(t, "acquire", acquire)
			report(t, "query", query)
			s := db.Stats()
			t.Logf("ids=%d idle=%d max_idle_closed=%d wait_count=%d", len(ids), s.Idle, s.MaxIdleClosed, s.WaitCount)
			if len(ids) != width+(rounds-1)*(width-tc.kept) || s.MaxIdleClosed != int64(rounds*(width-tc.kept)) || s.Idle != tc.kept {
				t.Fatal("unexpected connection reuse")
			}
		})
	}
}

func TestIdle(t *testing.T) {
	for _, tc := range []struct {
		name, port   string
		limit, pause time.Duration
	}{
		{"proxy", "PROXY_PORT", 0, 4 * time.Second},
		{"proxyEarlyClose", "PROXY_PORT", time.Second, 4 * time.Second},
		{"direct", "DB_PORT", 0, 62 * time.Second},
		{"minute", "MINUTE_PORT", 0, 62 * time.Second},
		{"minuteEarlyClose", "MINUTE_PORT", 55 * time.Second, 62 * time.Second},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			db := openPool(t, tc.port, width)
			db.SetConnMaxIdleTime(tc.limit)
			conn, first := request(t, db)
			closeConn(t, conn)
			conn, warm := request(t, db)
			closeConn(t, conn)
			time.Sleep(tc.pause)
			s := db.Stats()
			conn, after := request(t, db)
			closeConn(t, conn)
			t.Logf("idle_before=%d max_idle_time_closed=%d ids=%d->%d warm_acquire=%s after_acquire=%s after_query=%s", s.Idle, s.MaxIdleTimeClosed, warm.id, after.id, warm.acquire, after.acquire, after.query)
			if first.id != warm.id || warm.id == after.id || (s.MaxIdleTimeClosed == 1) != (tc.limit > 0) || (s.Idle == 1) != (tc.limit == 0) {
				t.Fatal("unexpected connection replacement")
			}
		})
	}
}

func TestPartialIdle(t *testing.T) {
	db := openPool(t, "PROXY_PORT", width)
	var held []*sql.Conn
	var before, low, after []uint64
	for range 4 {
		conn, obs := request(t, db)
		before = append(before, obs.id)
		held = append(held, conn)
	}
	for _, conn := range held {
		closeConn(t, conn)
	}
	for range 10 {
		time.Sleep(400 * time.Millisecond)
		conn, obs := request(t, db)
		low = append(low, obs.id)
		closeConn(t, conn)
	}
	held = nil
	for range 4 {
		conn, obs := request(t, db)
		after = append(after, obs.id)
		held = append(held, conn)
	}
	for _, conn := range held {
		closeConn(t, conn)
	}
	t.Logf("before=%v low=%v after=%v", before, low, after)
	if len(slices.Compact(low)) != 1 || low[0] != before[3] || after[0] != before[3] {
		t.Fatal("expected reuse of last returned connection")
	}
	for _, id := range after[1:] {
		if slices.Contains(before, id) {
			t.Fatal("inactive connection was not replaced")
		}
	}
}

func TestSession(t *testing.T) {
	db := openPool(t, "DB_PORT", 1)
	conn, first := request(t, db)
	if _, err := conn.ExecContext(t.Context(), "SET @pool_marker = 1"); err != nil {
		t.Fatal(err)
	}
	closeConn(t, conn)
	conn, next := request(t, db)
	var visible int
	if err := conn.QueryRowContext(t.Context(), "SELECT @pool_marker IS NOT NULL").Scan(&visible); err != nil {
		t.Fatal(err)
	}
	closeConn(t, conn)
	t.Logf("id=%d session_visible=%d", next.id, visible)
	if first.id != next.id || visible != 1 {
		t.Fatal("unexpected session state")
	}
}

func TestPoolWait(t *testing.T) {
	db := openPool(t, "DB_PORT", 1)
	db.SetMaxOpenConns(1)
	held, first := request(t, db)
	ctx, cancel := context.WithTimeout(t.Context(), 100*time.Millisecond)
	defer cancel()
	conn, err := db.Conn(ctx)
	if conn != nil {
		closeConn(t, conn)
	}
	closeConn(t, held)
	conn, next := request(t, db)
	closeConn(t, conn)
	s := db.Stats()
	t.Logf("error=%v wait_count=%d wait_duration=%s id=%d", err, s.WaitCount, s.WaitDuration, next.id)
	if !errors.Is(err, context.DeadlineExceeded) || first.id != next.id || s.WaitCount != 1 {
		t.Fatal("expected a timeout waiting for a free connection")
	}
}
