package controller

import (
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/QuantumNous/new-api/common"
	"github.com/QuantumNous/new-api/constant"
	"github.com/QuantumNous/new-api/model"
	"github.com/QuantumNous/new-api/relaykit/dto"
	"github.com/QuantumNous/new-api/service"
	"github.com/gin-gonic/gin"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestPelicanSweepTargetsOnlyProbesConfiguredPairsWithAChannel(t *testing.T) {
	available := []model.PelicanProbeTarget{
		{Group: "default", Model: "gpt-4.1"},
		{Group: "vip", Model: "gpt-4.1"},
	}
	cases := []struct {
		name       string
		configured []model.PelicanProbeTarget
		want       []model.PelicanProbeTarget
	}{
		// 没配置就是一个都不测：巡视不再是「自动覆盖全部可用组合」。
		{name: "no configured target", configured: nil, want: []model.PelicanProbeTarget{}},
		{name: "configured pairs", configured: available, want: available},
		// 配置的模型在该分组已经没有启用渠道时跳过，不去测一个必然失败的组合。
		{
			name:       "configured model lost its channel",
			configured: []model.PelicanProbeTarget{{Group: "vip", Model: "claude-opus"}},
			want:       []model.PelicanProbeTarget{},
		},
		// 只测配置里的组合，可测但没配置的分组不会被顺手带上。
		{
			name:       "unconfigured pairs stay untested",
			configured: []model.PelicanProbeTarget{{Group: "vip", Model: "gpt-4.1"}},
			want:       []model.PelicanProbeTarget{{Group: "vip", Model: "gpt-4.1"}},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			assert.Equal(t, tc.want, pelicanSweepTargets(tc.configured, available))
		})
	}
}

func TestPelicanProbeUserIdUsesTheAdminWhoSavedTheConfig(t *testing.T) {
	// 谁保存配置，探测的用量就记在谁名下。
	assert.Equal(t, 7, pelicanProbeUserId(model.PelicanTestConfig{OwnerUserId: 7}))
	// 旧配置没有记账身份时退回初始管理员，探测不会因为缺账主而停摆。
	assert.Equal(t, pelicanInitialAdminUserId, pelicanProbeUserId(model.PelicanTestConfig{}))
}

func TestPelicanProbeRegistrationExpiresAndIsTakenOver(t *testing.T) {
	target := model.PelicanProbeTarget{Group: "default", Model: "gpt-4.1"}
	t.Cleanup(func() { pelicanProbeRunning.Delete(target) })

	token, started := pelicanProbeBegin(target)
	require.True(t, started)
	assert.True(t, pelicanProbeActive(target))

	// 同一组合在跑时不会被再测一次。
	_, again := pelicanProbeBegin(target)
	assert.False(t, again)

	pelicanProbeEnd(target, token)
	assert.False(t, pelicanProbeActive(target))

	// 超过探测上限还留在登记表里（goroutine 卡死或被重启打断）：
	// 页面不该继续转圈，这个组合也要能重新触发。
	pelicanProbeRunning.Store(target, pelicanProbeRun{
		startedAt: time.Now().Add(-pelicanProbeStaleAfter - time.Minute).Unix(),
		token:     1,
	})
	assert.False(t, pelicanProbeActive(target))

	staleToken, restarted := pelicanProbeBegin(target)
	require.True(t, restarted)
	// 卡死的旧 goroutine 结束时不能把已经接管它的新登记删掉。
	pelicanProbeEnd(target, 1)
	assert.True(t, pelicanProbeActive(target))

	pelicanProbeEnd(target, staleToken)
	assert.False(t, pelicanProbeActive(target))
}

func TestPelicanStripCellsFollowTheSweepInterval(t *testing.T) {
	// 设置 30 分钟就是 48 格，设置 1 小时就是 24 格。
	assert.Equal(t, 48, model.PelicanStripCellsFor(30))
	assert.Equal(t, 24, model.PelicanStripCellsFor(60))
	assert.Equal(t, 12, model.PelicanStripCellsFor(120))
	// 不自动巡视时按 30 分钟切。
	assert.Equal(t, 48, model.PelicanStripCellsFor(0))
	assert.Equal(t, 1, model.PelicanStripCellsFor(model.PelicanMaxIntervalMinutes))
}

func TestPelicanStripWindowsCarriesTheLastSuccessIntoUnsampledCells(t *testing.T) {
	now := int64(1_800_000_000)
	interval := 60 // 24 格
	cellCount := model.PelicanStripCellsFor(interval)
	windowSeconds := int64(model.PelicanStripHours * 3600)
	cellSeconds := windowSeconds / int64(cellCount)
	windowStart := now - windowSeconds
	target := model.PelicanProbeTarget{Group: "default", Model: "gpt-4.1"}
	baseline := model.PelicanTestResult{
		Id:        1,
		Group:     "default",
		ModelName: "gpt-4.1",
		Status:    "success",
		Verdict:   "healthy",
		Score:     90,
		CreatedAt: windowStart - 300,
	}
	sampled := model.PelicanTestResult{
		Id:        2,
		Group:     "default",
		ModelName: "gpt-4.1",
		Status:    "success",
		Verdict:   "healthy",
		Score:     95,
		CreatedAt: windowStart + 5*cellSeconds + cellSeconds/2,
	}

	cells := pelicanStripWindows(
		[]model.PelicanProbeTarget{target},
		interval,
		[]model.PelicanTestResult{sampled},
		map[model.PelicanProbeTarget]*model.PelicanTestResult{target: &baseline},
		now,
	)[target]

	require.Len(t, cells, cellCount)
	for i, cell := range cells {
		assert.Equal(t, "healthy", cell.Verdict, "cell %d", i)
		assert.Equal(t, i == 5, cell.Sampled, "cell %d", i)
		if i < 5 {
			assert.Equal(t, 90, cell.Score, "cell %d carries pre-window baseline", i)
		} else {
			assert.Equal(t, 95, cell.Score, "cell %d carries sampled slot forward", i)
		}
	}

	// 没有窗口前基线时，最后一格的新采样绝不能倒涂过去 23 小时；ObservedAt 优先用于分桶。
	lateDegraded := model.PelicanTestResult{
		Id:         3,
		Group:      "default",
		ModelName:  "gpt-4.1",
		Status:     "success",
		Verdict:    "degraded",
		Score:      50,
		CreatedAt:  now - 10,
		ObservedAt: windowStart + 2*cellSeconds + 60,
	}
	freshCells := pelicanStripWindows(
		[]model.PelicanProbeTarget{target},
		interval,
		[]model.PelicanTestResult{lateDegraded},
		map[model.PelicanProbeTarget]*model.PelicanTestResult{target: &lateDegraded},
		now,
	)[target]
	require.Len(t, freshCells, cellCount)
	assert.Equal(t, "pending", freshCells[0].Verdict)
	assert.Equal(t, "pending", freshCells[1].Verdict)
	assert.Equal(t, "degraded", freshCells[2].Verdict)
	assert.True(t, freshCells[2].Sampled)
	assert.Equal(t, lateDegraded.ObservedAt, freshCells[2].TestedAt)
	assert.Equal(t, "degraded", freshCells[cellCount-1].Verdict)
	assert.False(t, freshCells[cellCount-1].Sampled)
}

func TestPelicanStripWindowsKeepsTransportFailuresOutOfTheStrip(t *testing.T) {
	now := int64(1_800_000_000)
	target := model.PelicanProbeTarget{Group: "default", Model: "gpt-4.1"}
	// 只有传输失败（上游 502 之类）时没有任何成功结果可沿用：格子留空，
	// 界面按默认绿渲染，不会因为一次 502 把整条染红。
	cells := pelicanStripWindows([]model.PelicanProbeTarget{target}, 30, nil, nil, now)[target]
	require.Len(t, cells, model.PelicanStripCellsFor(30))
	for i, cell := range cells {
		assert.Equal(t, "pending", cell.Verdict, "cell %d", i)
		assert.False(t, cell.Sampled, "cell %d", i)
	}
}

func TestPelicanRecoveryTargetsOnlyPicksUnavailableOnes(t *testing.T) {
	healthy := model.PelicanProbeTarget{Group: "default", Model: "gpt-4.1"}
	degraded := model.PelicanProbeTarget{Group: "vip", Model: "gpt-4.1"}
	untested := model.PelicanProbeTarget{Group: "free", Model: "claude"}
	latestSuccess := map[model.PelicanProbeTarget]*model.PelicanTestResult{
		healthy:  {Group: "default", ModelName: "gpt-4.1", Verdict: "healthy"},
		degraded: {Group: "vip", ModelName: "gpt-4.1", Verdict: "degraded"},
	}

	// 可用（healthy）的不补测；掉智的和从没成功过的每分钟都要补测。
	assert.Equal(t, []model.PelicanProbeTarget{degraded, untested},
		pelicanRecoveryTargets([]model.PelicanProbeTarget{healthy, degraded, untested}, latestSuccess))
}

// 一个分组只留智商最高的成员：低分的会被 magpie-ops 自己关掉，列出来只是噪音。
func TestPelicanStatusBeatsPicksTheHighestScoreInAGroup(t *testing.T) {
	best := pelicanModelStatus{Group: "codex-max", ModelName: "gpt-6.1-sol", Verdict: "healthy", Score: 100}
	worse := pelicanModelStatus{Group: "codex-max", ModelName: "gpt-6.1-terra", Verdict: "poor", Score: 20}
	untested := pelicanModelStatus{Group: "codex-max", ModelName: "gpt-5.5", Verdict: service.PelicanVerdictPending}

	assert.True(t, pelicanStatusBeats(best, worse))
	assert.False(t, pelicanStatusBeats(worse, best))
	// 没测过的不能顶掉已经有结论的那个，反过来可以。
	assert.False(t, pelicanStatusBeats(untested, worse))
	assert.True(t, pelicanStatusBeats(worse, untested))
}

// 上游地址、渠道与内部路径只给管理员看：普通用户拿到空串，页面用自己的通用说明。
func TestPelicanVisibleErrorHidesUpstreamDetailsFromUsers(t *testing.T) {
	raw := `Post "http://sub.example/v1/chat/completions": dial tcp: no such host`

	user := gin.CreateTestContextOnly(httptest.NewRecorder(), gin.New())
	user.Set("role", common.RoleCommonUser)
	assert.Empty(t, pelicanVisibleError(user, raw))

	admin := gin.CreateTestContextOnly(httptest.NewRecorder(), gin.New())
	admin.Set("role", common.RoleAdminUser)
	assert.Equal(t, raw, pelicanVisibleError(admin, raw))

	// 本来就没有错误时不用编一个出来。
	assert.Empty(t, pelicanVisibleError(admin, ""))
}

// 高倍率那一档自己挂了、便宜那档能服务：这一行算可用（回退不对外解释）。
func TestPelicanMergeLaddersTreatsACheaperTierAsServing(t *testing.T) {
	cfg := model.PelicanTestConfig{MagpieGroups: []model.PelicanMagpieGroup{
		{Group: "pro-25", MagpieGroup: "gpt-x-0.25x"},
		{Group: "pro-15", MagpieGroup: "gpt-x-0.15x"},
		{Group: "pro-10", MagpieGroup: "gpt-x-0.1x"},
	}}
	slots := map[string]pelicanLadderSlot{
		"gpt-x-0.25x": {family: "gpt-x", tier: 0.25},
		"gpt-x-0.15x": {family: "gpt-x", tier: 0.15},
		"gpt-x-0.1x":  {family: "gpt-x", tier: 0.1},
	}
	cell := func(verdict string) []pelicanStripCell {
		return []pelicanStripCell{{Start: 1, Verdict: verdict, Sampled: true}}
	}
	statuses := []pelicanModelStatus{
		{Group: "pro-25", Verdict: service.PelicanVerdictDegraded, Strip: cell(service.PelicanVerdictDegraded)},
		{Group: "pro-15", Verdict: service.PelicanVerdictDegraded, Strip: cell(service.PelicanVerdictDegraded)},
		{Group: "pro-10", Verdict: service.PelicanVerdictHealthy, Strip: cell(service.PelicanVerdictHealthy)},
	}

	pelicanMergeLadders(statuses, cfg, slots)

	// 便宜那档能服务：上面两档都算可用。
	assert.Equal(t, service.PelicanVerdictHealthy, statuses[0].Verdict)
	assert.Equal(t, service.PelicanVerdictHealthy, statuses[1].Verdict)
	assert.Equal(t, service.PelicanVerdictHealthy, statuses[2].Verdict)

	// 整条链都挂了就没有可用的档，谁也不能被带绿。
	down := []pelicanModelStatus{
		{Group: "pro-25", Verdict: service.PelicanVerdictDegraded, Strip: cell(service.PelicanVerdictDegraded)},
		{Group: "pro-10", Verdict: service.PelicanVerdictPoor, Strip: cell(service.PelicanVerdictPoor)},
	}
	pelicanMergeLadders(down, cfg, slots)
	assert.Equal(t, service.PelicanVerdictDegraded, down[0].Verdict)
	assert.Equal(t, service.PelicanVerdictPoor, down[1].Verdict)
}

func TestChannelTestBuildResponsesMaxOutputTokens(t *testing.T) {
	req := buildTestRequest("gpt-5-codex", string(constant.EndpointTypeOpenAIResponse), nil, true, channelTestOptions{
		Prompt:    "draw pelican",
		MaxTokens: pelicanProbeMaxTokens,
	})
	respReq, ok := req.(*dto.OpenAIResponsesRequest)
	require.True(t, ok)
	require.NotNil(t, respReq.MaxOutputTokens)
	assert.Equal(t, uint(pelicanProbeMaxTokens), *respReq.MaxOutputTokens)

	autoCodexReq := buildTestRequest("gpt-5-codex", "", nil, true, channelTestOptions{
		Prompt:    "draw pelican",
		MaxTokens: pelicanProbeMaxTokens,
	})
	autoRespReq, ok := autoCodexReq.(*dto.OpenAIResponsesRequest)
	require.True(t, ok)
	require.NotNil(t, autoRespReq.MaxOutputTokens)
	assert.Equal(t, uint(pelicanProbeMaxTokens), *autoRespReq.MaxOutputTokens)
}

func TestPelicanOverviewFailedMetadataStatusAndOptionRedaction(t *testing.T) {
	setupPelicanMagpieDB(t)
	require.NoError(t, model.DB.AutoMigrate(&model.Ability{}))

	priority := int64(10)
	require.NoError(t, model.DB.Create(&model.Ability{
		Group:     "vip",
		Model:     "gpt-4.1",
		ChannelId: 42,
		Enabled:   true,
		Priority:  &priority,
	}).Error)
	require.NoError(t, model.SavePelicanTestConfig(model.PelicanTestConfig{
		Targets:         []model.PelicanProbeTarget{{Group: "vip", Model: "gpt-4.1"}},
		IntervalMinutes: 30,
		OwnerUserId:     1,
		MagpieURL:       "http://127.0.0.1:7788",
		MagpieToken:     "super-secret-magpie-token",
	}))
	failed := &model.PelicanTestResult{
		ModelName: "gpt-4.1",
		Group:     "vip",
		ChannelId: 42,
		Status:    "failed",
		Verdict:   service.PelicanVerdictFailed,
		Error:     "upstream 502 bad gateway",
		CreatedAt: 1700000555,
	}
	require.NoError(t, model.SavePelicanTestResult(failed))

	// GET /api/pelican/overview：尚无成功记录时，失败记录的渠道、时间、主键与错误要对管理员可见。
	overviewRec := httptest.NewRecorder()
	overviewCtx, _ := gin.CreateTestContext(overviewRec)
	overviewCtx.Request = httptest.NewRequest(http.MethodGet, "/api/pelican/overview", nil)
	overviewCtx.Set("role", common.RoleAdminUser)
	GetPelicanOverview(overviewCtx)
	require.Equal(t, http.StatusOK, overviewRec.Code)
	var overviewResp struct {
		Success bool `json:"success"`
		Data    struct {
			Models []pelicanModelStatus `json:"models"`
		} `json:"data"`
	}
	require.NoError(t, common.Unmarshal(overviewRec.Body.Bytes(), &overviewResp))
	require.Len(t, overviewResp.Data.Models, 1)
	item := overviewResp.Data.Models[0]
	assert.Equal(t, service.PelicanVerdictPending, item.Verdict)
	assert.Equal(t, "upstream 502 bad gateway", item.LastError)
	assert.Equal(t, int64(1700000555), item.TestedAt)
	assert.Equal(t, 42, item.ChannelId)
	assert.Equal(t, failed.Id, item.ResultId)

	// GET /api/option/：绝不能暴露明文 magpie_token。
	optRec := httptest.NewRecorder()
	optCtx, _ := gin.CreateTestContext(optRec)
	optCtx.Request = httptest.NewRequest(http.MethodGet, "/api/option/", nil)
	GetOptions(optCtx)
	require.Equal(t, http.StatusOK, optRec.Code)
	assert.NotContains(t, optRec.Body.String(), "super-secret-magpie-token")
	assert.Contains(t, optRec.Body.String(), "PelicanTestConfig")

	// GET /api/status：仅绑定 magpie（Targets 为空）时 model_iq_configured 也应为 true。
	require.NoError(t, model.SavePelicanTestConfig(model.PelicanTestConfig{
		IntervalMinutes: 30,
		MagpieURL:       "http://127.0.0.1:7788",
		MagpieToken:     "super-secret-magpie-token",
		MagpieGroups:    []model.PelicanMagpieGroup{{Group: "codex", MagpieGroup: "never-stuck"}},
	}))
	statusRec := httptest.NewRecorder()
	statusCtx, _ := gin.CreateTestContext(statusRec)
	statusCtx.Request = httptest.NewRequest(http.MethodGet, "/api/status", nil)
	GetStatus(statusCtx)
	require.Equal(t, http.StatusOK, statusRec.Code)
	assert.Contains(t, statusRec.Body.String(), `"model_iq_configured":true`)
}
