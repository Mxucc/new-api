package service

import (
	"net/http"
	"slices"
	"strings"
	"sync"
	"time"

	"github.com/QuantumNous/new-api/relaykit/types"
	"github.com/QuantumNous/new-api/setting/operation_setting"
	"github.com/QuantumNous/new-api/setting/ratio_setting"
)

const (
	autoGroupFailureWindow        = 60 * time.Second
	autoGroupBaseCooldown         = 15 * time.Second
	autoGroupMaxCooldown          = 120 * time.Second
	autoGroupFailureThreshold     = 2
	autoGroupHealthMaxTrackedKeys = 4096
)

type autoGroupHealthEntry struct {
	consecutiveFailures int
	trips               int
	lastFailureAt       time.Time
	cooldownUntil       time.Time
}

var autoGroupHealth = struct {
	mu      sync.RWMutex
	entries map[string]*autoGroupHealthEntry
}{
	entries: make(map[string]*autoGroupHealthEntry),
}

func autoGroupHealthKey(group, modelName string) string {
	group = strings.TrimSpace(group)
	normalizedModel := strings.TrimSpace(ratio_setting.RoutingMatchModelName(modelName))
	if normalizedModel == "" {
		normalizedModel = strings.TrimSpace(modelName)
	}
	return group + "\x00" + normalizedModel
}

func isSevereGroupFailure(err *types.NewAPIError) bool {
	if err == nil {
		return false
	}
	if err.GetErrorCode() == types.ErrorCodeDoRequestFailed {
		return true
	}
	switch err.StatusCode {
	case http.StatusRequestTimeout,
		http.StatusBadGateway,
		http.StatusServiceUnavailable,
		http.StatusGatewayTimeout,
		524:
		return true
	default:
		return false
	}
}

func isGroupHealthFailure(err *types.NewAPIError) bool {
	if err == nil || RelayErrorSource(err) == "local" {
		return false
	}
	if types.IsChannelError(err) || isSevereGroupFailure(err) {
		return true
	}
	if types.IsSkipRetryError(err) {
		return false
	}
	code := err.StatusCode
	if code >= 200 && code < 300 {
		return false
	}
	if code < 100 || code > 599 {
		return true
	}
	if operation_setting.IsAlwaysSkipRetryCode(err.GetErrorCode()) || operation_setting.IsAlwaysSkipRetryStatusCode(code) {
		return false
	}
	return operation_setting.ShouldRetryByStatusCode(code)
}

// RecordAutoGroupFailure updates the rolling failure/circuit-breaker state for
// a concrete group and model after a failed relay attempt.
func RecordAutoGroupFailure(group, modelName string, err *types.NewAPIError) {
	if group == "" || group == "auto" || !isGroupHealthFailure(err) {
		return
	}
	RecordAutoGroupFailureAt(group, modelName, isSevereGroupFailure(err), time.Now())
}

// RecordAutoGroupFailureAt is the time-injected entry point used by RecordAutoGroupFailure and tests.
func RecordAutoGroupFailureAt(group, modelName string, immediateTrip bool, now time.Time) {
	if group == "" || group == "auto" {
		return
	}
	key := autoGroupHealthKey(group, modelName)

	autoGroupHealth.mu.Lock()
	defer autoGroupHealth.mu.Unlock()

	entry, exists := autoGroupHealth.entries[key]
	if !exists {
		if len(autoGroupHealth.entries) >= autoGroupHealthMaxTrackedKeys {
			evictAutoGroupHealthLocked(now)
		}
		entry = &autoGroupHealthEntry{}
		autoGroupHealth.entries[key] = entry
	}

	if !entry.lastFailureAt.IsZero() && now.Sub(entry.lastFailureAt) > autoGroupFailureWindow {
		entry.consecutiveFailures = 0
	}
	entry.consecutiveFailures++
	entry.lastFailureAt = now

	if immediateTrip || entry.consecutiveFailures >= autoGroupFailureThreshold {
		entry.trips = min(entry.trips+1, 8)
		shift := min(entry.trips-1, 3)
		cooldown := min(autoGroupBaseCooldown<<shift, autoGroupMaxCooldown)
		until := now.Add(cooldown)
		if until.After(entry.cooldownUntil) {
			entry.cooldownUntil = until
		}
	}
}

// RecordAutoGroupSuccess clears any active cooldown or failure streak for (group, modelName).
func RecordAutoGroupSuccess(group, modelName string) {
	if group == "" || group == "auto" {
		return
	}
	key := autoGroupHealthKey(group, modelName)
	autoGroupHealth.mu.Lock()
	delete(autoGroupHealth.entries, key)
	autoGroupHealth.mu.Unlock()
}

// OrderAutoGroupsByHealth keeps healthy groups in their configured order first
// and places groups currently in circuit-breaker cooldown at the end (ordered
// by earliest recovery), so degraded groups are bypassed without rendering all-cooled
// configurations unreachable.
func OrderAutoGroupsByHealth(groups []string, modelName string) []string {
	return OrderAutoGroupsByHealthAt(groups, modelName, time.Now())
}

// OrderAutoGroupsByHealthAt orders groups at a specific timestamp.
func OrderAutoGroupsByHealthAt(groups []string, modelName string, now time.Time) []string {
	if len(groups) <= 1 {
		return groups
	}

	type cooledGroup struct {
		name  string
		until time.Time
		index int
	}

	autoGroupHealth.mu.RLock()
	healthy := make([]string, 0, len(groups))
	var cooled []cooledGroup
	for idx, group := range groups {
		entry := autoGroupHealth.entries[autoGroupHealthKey(group, modelName)]
		if entry != nil && entry.cooldownUntil.After(now) {
			cooled = append(cooled, cooledGroup{
				name:  group,
				until: entry.cooldownUntil,
				index: idx,
			})
			continue
		}
		healthy = append(healthy, group)
	}
	autoGroupHealth.mu.RUnlock()

	if len(cooled) == 0 {
		return groups
	}

	slices.SortFunc(cooled, func(a, b cooledGroup) int {
		if !a.until.Equal(b.until) {
			if a.until.Before(b.until) {
				return -1
			}
			return 1
		}
		return a.index - b.index
	})

	for _, item := range cooled {
		healthy = append(healthy, item.name)
	}
	return healthy
}

// ResetAutoGroupHealthForTest clears all in-memory group health entries.
func ResetAutoGroupHealthForTest() {
	autoGroupHealth.mu.Lock()
	clear(autoGroupHealth.entries)
	autoGroupHealth.mu.Unlock()
}

func evictAutoGroupHealthLocked(now time.Time) {
	var oldestKey string
	var oldestTime time.Time
	for key, entry := range autoGroupHealth.entries {
		if !entry.cooldownUntil.After(now) && now.Sub(entry.lastFailureAt) > autoGroupFailureWindow {
			delete(autoGroupHealth.entries, key)
			continue
		}
		if oldestKey == "" || entry.lastFailureAt.Before(oldestTime) {
			oldestKey = key
			oldestTime = entry.lastFailureAt
		}
	}
	if len(autoGroupHealth.entries) >= autoGroupHealthMaxTrackedKeys && oldestKey != "" {
		delete(autoGroupHealth.entries, oldestKey)
	}
}
