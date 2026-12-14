package main

import (
	"errors"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"golang.org/x/sys/unix"
)

// Zero preserves the current control. The immutable cumulative patch is also
// returned by status, including after loss of the resize reply or host restart.
type resizeLimits struct {
	Period int64 `json:"cpuPeriod"`
	Quota  int64 `json:"cpuQuota"`
	Shares int64 `json:"cpuShares"`
	Memory int64 `json:"memoryLimitInBytes"`
}

type controlChange struct {
	path, before, after string
}

type controlTransaction struct{ rollback []controlChange }

var errMemoryBusy = errors.New("memory limit below current guest container usage")

func (c *container) ownsCgroup() bool {
	group, err := os.ReadFile(fmt.Sprintf("/proc/%d/cgroup", c.initPID))
	return err == nil && strings.TrimSpace(string(group)) == "0::/nautilus/"+c.id &&
		unix.PidfdSendSignal(c.pidfd, 0, nil, 0) == nil
}

func readControl(path string) (string, error) {
	b, err := os.ReadFile(path)
	return strings.TrimSpace(string(b)), err
}

func setControl(path, value string) error {
	// Never create a missing control on a kernel without the controller.
	f, err := os.OpenFile(path, os.O_WRONLY|os.O_TRUNC, 0)
	if err != nil {
		return err
	}
	_, err = f.WriteString(value)
	closeErr := f.Close()
	if err != nil {
		return err
	}
	if closeErr != nil {
		return closeErr
	}
	actual, err := readControl(path)
	if err != nil {
		return err
	}
	if actual != value {
		return fmt.Errorf("%s: read %q after writing %q", path, actual, value)
	}
	return nil
}

func limit(value int64) string {
	if value == -1 {
		return "max"
	}
	return strconv.FormatInt(value, 10)
}

func (r resizeLimits) plan(dir string) ([]controlChange, error) {
	if (r.Period != 0 && (r.Period < 1000 || r.Period > 1000000)) ||
		(r.Quota != 0 && r.Quota != -1 && r.Quota < 1000) ||
		(r.Shares != 0 && (r.Shares < 2 || r.Shares > 262144)) || r.Memory < -1 {
		return nil, errors.New("invalid guest resize limits")
	}
	var changes []controlChange
	add := func(name string, target func(string) (string, error)) error {
		path := filepath.Join(dir, name)
		before, err := readControl(path)
		if err != nil {
			return err
		}
		after, err := target(before)
		if err != nil {
			return err
		}
		if before != after {
			changes = append(changes, controlChange{path, before, after})
		}
		return nil
	}
	if r.Period != 0 || r.Quota != 0 {
		err := add("cpu.max", func(old string) (string, error) {
			fields := strings.Fields(old)
			if len(fields) != 2 {
				return "", errors.New("malformed cpu.max")
			}
			if r.Period != 0 {
				fields[1] = limit(r.Period)
			}
			if r.Quota != 0 {
				fields[0] = limit(r.Quota)
			}
			return strings.Join(fields, " "), nil
		})
		if err != nil {
			return nil, err
		}
	}
	if r.Shares != 0 {
		// Same mapping as the guest runc's opencontainers/cgroups.
		x := math.Log2(float64(r.Shares))
		weight := int64(math.Ceil(math.Pow(10, (x*x+125*x)/612-7.0/34)))
		if err := add("cpu.weight", func(string) (string, error) { return limit(min(10000, max(1, weight))), nil }); err != nil {
			return nil, err
		}
	}
	if r.Memory != 0 {
		n := r.Memory
		if n > 0 {
			page := int64(os.Getpagesize())
			n = n / page * page
			if n == 0 {
				return nil, errMemoryBusy
			}
		}
		if err := add("memory.max", func(string) (string, error) { return limit(n), nil }); err != nil {
			return nil, err
		}
	}
	return changes, nil
}

// Called under the container or Pod accounting lock. Keep the original values until every rollback write
// succeeds so a subsequent status or stop can retry a partial restoration.
func (c *controlTransaction) restoreControls() error {
	var result error
	for i := len(c.rollback) - 1; i >= 0; i-- {
		change := c.rollback[i]
		if err := setControl(change.path, change.before); err != nil {
			result = errors.Join(result, err)
		}
	}
	if result == nil {
		c.rollback = nil
	}
	return result
}

func (c *controlTransaction) applyControls(dir string, changes []controlChange, alive func() bool) (err error) {
	defer func() {
		if err != nil {
			if restore := c.restoreControls(); restore != nil {
				err = fmt.Errorf("resize failed: %v; rollback pending: %w", err, restore)
			}
		} else {
			c.rollback = nil
		}
	}()
	frozen := false
	for _, change := range changes {
		if filepath.Base(change.path) == "memory.max" && change.after != "max" {
			freeze := filepath.Join(dir, "cgroup.freeze")
			current, e := readControl(freeze)
			if e != nil {
				return e
			}
			if current != "0" {
				return errors.New("guest cgroup already frozen")
			}
			c.rollback = append(c.rollback, controlChange{freeze, "0", "1"})
			if e = setControl(freeze, "1"); e != nil {
				return e
			}
			frozen = true
			deadline := time.Now().Add(time.Second)
			for {
				events, e := counters(filepath.Join(dir, "cgroup.events"), "frozen")
				if e != nil {
					return e
				}
				if events["frozen"] == 1 {
					break
				}
				if time.Now().After(deadline) {
					return errors.New("guest cgroup did not freeze")
				}
				time.Sleep(time.Millisecond)
			}
			usage, e := readControl(filepath.Join(dir, "memory.current"))
			if e != nil {
				return e
			}
			used, e := strconv.ParseInt(usage, 10, 64)
			if e != nil {
				return e
			}
			ceiling, e := strconv.ParseInt(change.after, 10, 64)
			if e != nil {
				return e
			}
			if used > ceiling {
				return errMemoryBusy
			}
		}
		c.rollback = append(c.rollback, change)
		if err = setControl(change.path, change.after); err != nil {
			return err
		}
	}
	if !alive() {
		return errors.New("guest init exited during resize")
	}
	if frozen {
		return setControl(filepath.Join(dir, "cgroup.freeze"), "0")
	}
	return nil
}

func (c *container) resize(patch *resizeLimits) error {
	dir := filepath.Join(podCgroup, c.id)
	changes, err := patch.plan(dir)
	if err != nil {
		return err
	}
	if err = c.applyControls(dir, changes, c.ownsCgroup); err != nil {
		return err
	}
	next := *c.s.Limits
	if patch.Period != 0 {
		next.Period = patch.Period
	}
	if patch.Quota != 0 {
		next.Quota = patch.Quota
	}
	if patch.Shares != 0 {
		next.Shares = patch.Shares
	}
	if patch.Memory != 0 {
		next.Memory = patch.Memory
	}
	c.s.Limits = &next
	return nil
}

// The agent and runc run outside this subtree. A memory change freezes only
// workload processes. The kernel is the source of truth across host restarts.
func (c *controlTransaction) podLimits(dir string, target *resizeLimits) response {
	if err := c.restoreControls(); err != nil {
		return fail("runtime", err)
	}
	if target != nil {
		if target.Period < 1000 || target.Quota < 1000 || target.Memory <= 0 || target.Memory%int64(os.Getpagesize()) != 0 || target.Shares != 0 {
			return fail("invalid", "expected a complete, page-aligned Pod CPU and memory budget")
		}
		changes, err := target.plan(dir)
		if err != nil {
			return fail("invalid", err)
		}
		if err = c.applyControls(dir, changes, func() bool { return true }); err != nil {
			if errors.Is(err, errMemoryBusy) {
				return fail("conflict", err)
			}
			return fail("runtime", err)
		}
	}
	cpu, err := readControl(filepath.Join(dir, "cpu.max"))
	if err != nil {
		return fail("runtime", err)
	}
	memory, err := readControl(filepath.Join(dir, "memory.max"))
	if err != nil {
		return fail("runtime", err)
	}
	values := strings.Fields(cpu)
	if len(values) != 2 {
		return fail("runtime", "invalid Pod cpu.max")
	}
	quota, eq := strconv.ParseInt(values[0], 10, 64)
	period, ep := strconv.ParseInt(values[1], 10, 64)
	bytes, em := strconv.ParseInt(memory, 10, 64)
	if eq != nil || ep != nil || em != nil || quota <= 0 || period <= 0 || bytes <= 0 {
		return fail("runtime", "invalid Pod control")
	}
	observed := resizeLimits{Quota: quota, Period: period, Memory: bytes}
	return success(status{Limits: &observed})
}
