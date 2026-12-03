package service

import (
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestServiceStatusOfSuccessRate(t *testing.T) {
	tests := []struct {
		name    string
		rate    float64
		reports int64
		want    string
	}{
		// 服务状态只有可用与不可用：没人用不算挂了。
		{name: "no traffic is available", rate: 0, reports: 0, want: ServiceStatusAvailable},
		{name: "99% is available", rate: 99, reports: 1000, want: ServiceStatusAvailable},
		{name: "100% is available", rate: 100, reports: 1000, want: ServiceStatusAvailable},
		{name: "just below 99% is still available", rate: 98.99, reports: 1000, want: ServiceStatusAvailable},
		{name: "95% is available", rate: 95, reports: 1000, want: ServiceStatusAvailable},
		{name: "just below 95% is unavailable", rate: 94.99, reports: 1000, want: ServiceStatusUnavailable},
		{name: "half failing is unavailable", rate: 50, reports: 1000, want: ServiceStatusUnavailable},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			assert.Equal(t, tt.want, ServiceStatusOfSuccessRate(tt.rate, tt.reports))
		})
	}
}

func TestBuildServiceStatusPlacesSamplesOnTheCellGrid(t *testing.T) {
	now := time.Unix(1_700_000_000, 0)
	// 24 小时窗口切成 48 格，每格 1800 秒。
	samples := []ServiceStatusSample{
		{Model: "gpt-4.1", BucketTs: now.Unix() - 1800, Requests: 90, Successes: 90, LatencyMs: 90 * 1000},
		{Model: "gpt-4.1", BucketTs: now.Unix() - 3600, Requests: 10, Successes: 5, LatencyMs: 10 * 4000},
		{Model: "claude", BucketTs: now.Unix() - 1800, Requests: 10, Successes: 10, LatencyMs: 10 * 500},
	}
	view := BuildServiceStatus(samples, 24, now)

	require.Equal(t, 48, len(view.Cells))
	assert.Equal(t, int64(1800), view.CellSeconds)
	assert.Equal(t, now.Unix(), view.WindowEnd)
	assert.Equal(t, now.Unix()-24*3600, view.WindowStart)
	assert.Equal(t, now.Unix()-1800, view.DataThrough)

	// 最近一格：100 请求 / 100 成功 (gpt 90 + claude 10)，可用率 100%。
	last := view.Cells[len(view.Cells)-1]
	assert.Equal(t, int64(100), last.Requests)
	assert.InDelta(t, 100.0, last.SuccessRate, 0.001)
	assert.Equal(t, ServiceStatusAvailable, last.Status)

	// 倒数第二格：只有 gpt-4.1 的 10 请求 5 成功 → 50%。
	second := view.Cells[len(view.Cells)-2]
	assert.Equal(t, int64(10), second.Requests)
	assert.InDelta(t, 50.0, second.SuccessRate, 0.001)
	assert.Equal(t, ServiceStatusUnavailable, second.Status)

	// 没有流量的格子按可用处理，时间轴完整且不会画成故障。
	assert.Equal(t, ServiceStatusAvailable, view.Cells[0].Status)
	assert.Zero(t, view.Cells[0].Requests)

	assert.Equal(t, int64(110), view.Requests)
	assert.InDelta(t, 95.45, view.SuccessRate, 0.01)
	assert.Equal(t, ServiceStatusAvailable, view.Status)
}

func TestBuildServiceStatusAggregatesPerModel(t *testing.T) {
	now := time.Unix(1_700_000_000, 0)
	samples := []ServiceStatusSample{
		{Model: "gpt-4.1", BucketTs: now.Unix() - 60, Requests: 60, Successes: 60, LatencyMs: 60 * 800},
		{Model: "gpt-4.1", BucketTs: now.Unix() - 7200, Requests: 40, Successes: 38, LatencyMs: 40 * 1700},
		{Model: "claude", BucketTs: now.Unix() - 60, Requests: 1, Successes: 1, LatencyMs: 300},
		// 窗口外采样必须被丢掉。
		{Model: "claude", BucketTs: now.Unix() - 25*3600, Requests: 500, Successes: 0},
	}
	view := BuildServiceStatus(samples, 24, now)

	require.Len(t, view.Models, 2)
	// 按请求量倒序，主力模型在前。
	assert.Equal(t, "gpt-4.1", view.Models[0].ModelName)
	assert.Equal(t, "claude", view.Models[1].ModelName)

	gpt := view.Models[0]
	assert.Equal(t, int64(100), gpt.Requests)
	assert.InDelta(t, 98.0, gpt.SuccessRate, 0.001)
	// 98% 属于正常抖动，仍然算可用。
	assert.Equal(t, ServiceStatusAvailable, gpt.Status)
	// 延迟按请求数加权：(60*800 + 40*1700) / 100 = 1160。
	assert.Equal(t, int64(1160), gpt.AvgLatencyMs)
	assert.Equal(t, 48, len(gpt.Cells))
	assert.Equal(t, ServiceStatusAvailable, gpt.Cells[47].Status)
	// 那一格是 38/40 = 95%，正好在门槛上，算可用。
	assert.Equal(t, ServiceStatusAvailable, gpt.Cells[44].Status)

	// 窗口外的 500 次失败不能污染 claude 的状态。
	assert.False(t, view.Models[1].ModelName == "claude" && view.Models[1].Requests > 1)
	assert.Equal(t, int64(1), view.Models[1].Requests)
	assert.Equal(t, ServiceStatusAvailable, view.Models[1].Status)
}

func TestBuildServiceStatusWithoutTrafficReportsAvailable(t *testing.T) {
	now := time.Unix(1_700_000_000, 0)
	view := BuildServiceStatus(nil, 72, now)

	// 没有任何流量：状态是可用（不是故障），时间轴按可用铺满。
	assert.Equal(t, ServiceStatusAvailable, view.Status)
	assert.Zero(t, view.Requests)
	assert.Zero(t, view.DataThrough)
	assert.Empty(t, view.Models)
	assert.Equal(t, 72, view.WindowHours)
	// 72 小时 / 48 格 = 5400 秒。
	assert.Equal(t, int64(5400), view.CellSeconds)
	require.Len(t, view.Cells, 48)
	for _, cell := range view.Cells {
		assert.Equal(t, ServiceStatusAvailable, cell.Status)
	}
}

func TestBuildServiceStatusForBucketAvoidsHourlyZebraStriping(t *testing.T) {
	now := time.Date(2026, 12, 4, 13, 37, 0, 0, time.UTC)
	cases := []struct {
		name            string
		hours           int
		wantCells       int
		wantCellSeconds int64
	}{
		{name: "24h uses 24 1h cells", hours: 24, wantCells: 24, wantCellSeconds: 3600},
		{name: "72h uses 36 2h cells", hours: 72, wantCells: 36, wantCellSeconds: 7200},
		{name: "168h uses 42 4h cells", hours: 168, wantCells: 42, wantCellSeconds: 14400},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			windowStart, windowEnd, cellSeconds, cellCount := ServiceStatusWindow(tc.hours, 3600, now)
			require.Equal(t, tc.wantCells, cellCount)
			require.Equal(t, tc.wantCellSeconds, cellSeconds)
			assert.Zero(t, cellSeconds%3600)
			assert.Zero(t, windowStart%cellSeconds)
			assert.Equal(t, now.Unix(), windowEnd)

			var samples []ServiceStatusSample
			for bucketTs := windowStart; bucketTs <= windowEnd; bucketTs += 3600 {
				samples = append(samples, ServiceStatusSample{
					Group:     "default",
					Model:     "gpt-4.1",
					BucketTs:  bucketTs,
					Requests:  10,
					Successes: 0,
					LatencyMs: 5000,
				})
			}

			view := BuildServiceStatusForBucket(samples, tc.hours, 3600, now)
			require.Len(t, view.Cells, tc.wantCells)
			assert.Equal(t, tc.wantCellSeconds, view.CellSeconds)
			assert.Equal(t, windowStart, view.WindowStart)
			assert.Equal(t, now.Unix(), view.WindowEnd)
			assert.Equal(t, ServiceStatusUnavailable, view.Status)

			for i, cell := range view.Cells {
				assert.Equal(t, ServiceStatusUnavailable, cell.Status, "cell %d should not be an empty green stripe", i)
				assert.Greater(t, cell.Requests, int64(0), "cell %d should aggregate at least one hourly bucket", i)
			}

			lastCell := view.Cells[len(view.Cells)-1]
			assert.LessOrEqual(t, lastCell.Start, now.Unix())
			assert.Greater(t, lastCell.Start+view.CellSeconds, now.Unix())
		})
	}
}

func TestBuildServiceStatusForBucketAlignsWindowBoundaries(t *testing.T) {
	// Exact hour boundary: active bucket at 16:00 must land in the final cell.
	exactHour := time.Date(2026, 12, 4, 16, 0, 0, 0, time.UTC)
	windowStart, windowEnd, cellSeconds, cellCount := ServiceStatusWindow(24, 3600, exactHour)
	require.Equal(t, 24, cellCount)
	require.Equal(t, int64(3600), cellSeconds)
	assert.Equal(t, exactHour.Add(-23*time.Hour).Unix(), windowStart)
	assert.Equal(t, exactHour.Unix(), windowEnd)

	view := BuildServiceStatusForBucket([]ServiceStatusSample{
		{Group: "default", Model: "gpt-4.1", BucketTs: windowStart, Requests: 5, Successes: 0},
		{Group: "default", Model: "gpt-4.1", BucketTs: exactHour.Unix(), Requests: 5, Successes: 5},
	}, 24, 3600, exactHour)

	require.Len(t, view.Cells, 24)
	assert.Equal(t, int64(5), view.Cells[0].Requests)
	assert.Equal(t, ServiceStatusUnavailable, view.Cells[0].Status)
	assert.Equal(t, int64(5), view.Cells[23].Requests)
	assert.Equal(t, ServiceStatusAvailable, view.Cells[23].Status)

	// Sub-hour buckets (5min = 300s) keep 48 cells with cellSeconds aligned to 300s.
	subHourView := BuildServiceStatusForBucket(nil, 24, 300, exactHour)
	require.Len(t, subHourView.Cells, 48)
	assert.Equal(t, int64(1800), subHourView.CellSeconds)
}
