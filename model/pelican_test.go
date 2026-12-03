package model

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/QuantumNous/new-api/common"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func resetPelicanResults(t *testing.T) {
	t.Helper()
	require.NoError(t, DB.Exec("DELETE FROM pelican_test_results").Error)
}

// setPelicanOption 直接在内存配置里写一个键，测试结束后还原。
func setPelicanOption(t *testing.T, key, value string) {
	t.Helper()
	common.OptionMapRWMutex.Lock()
	previous, existed := common.OptionMap[key]
	if common.OptionMap == nil {
		common.OptionMap = map[string]string{}
	}
	common.OptionMap[key] = value
	common.OptionMapRWMutex.Unlock()
	t.Cleanup(func() {
		common.OptionMapRWMutex.Lock()
		defer common.OptionMapRWMutex.Unlock()
		if !existed {
			delete(common.OptionMap, key)
			return
		}
		common.OptionMap[key] = previous
	})
}

func TestSavePelicanTestResultKeepsTheNewestPerPair(t *testing.T) {
	resetPelicanResults(t)

	// 单模型保留 pelicanRetentionPerModel 条，写多一条把最旧的挤掉；
	// 同一模型的另一个分组仍然各自保留最近一次。
	for i := range pelicanRetentionPerModel + 5 {
		require.NoError(t, SavePelicanTestResult(&PelicanTestResult{
			ModelName: "gpt-4.1",
			Group:     "default",
			Status:    "success",
			Verdict:   "healthy",
			Score:     i,
			CreatedAt: int64(1700000000 + i),
		}))
	}
	require.NoError(t, SavePelicanTestResult(&PelicanTestResult{
		ModelName: "gpt-4.1",
		Group:     "vip",
		Status:    "success",
		Verdict:   "poor",
		Score:     30,
		Output:    "<svg id=\"vip\"></svg>",
		CreatedAt: 1700000800,
	}))
	// default 分组再写满一轮：不能把 vip 分组的同模型记录或动画源码裁掉。
	for i := range pelicanRetentionPerModel + 5 {
		require.NoError(t, SavePelicanTestResult(&PelicanTestResult{
			ModelName: "gpt-4.1",
			Group:     "default",
			Status:    "success",
			Verdict:   "healthy",
			Score:     500 + i,
			Output:    "<svg id=\"default\"></svg>",
			CreatedAt: int64(1700001000 + i),
		}))
	}
	require.NoError(t, SavePelicanTestResult(&PelicanTestResult{
		ModelName: "claude-opus",
		Group:     "default",
		Status:    "failed",
		Verdict:   "failed",
		Error:     "upstream 502",
		CreatedAt: 1700002000,
	}))

	var storedDefault, storedVIP int64
	require.NoError(t, DB.Model(&PelicanTestResult{}).Where("model_name = ? AND "+commonGroupCol+" = ?", "gpt-4.1", "default").Count(&storedDefault).Error)
	require.NoError(t, DB.Model(&PelicanTestResult{}).Where("model_name = ? AND "+commonGroupCol+" = ?", "gpt-4.1", "vip").Count(&storedVIP).Error)
	assert.Equal(t, int64(pelicanRetentionPerModel), storedDefault)
	assert.Equal(t, int64(1), storedVIP)

	latest, err := GetLatestPelicanResults()
	require.NoError(t, err)
	require.Len(t, latest, 3)
	// default 分组的最新一次是最后写入的那条。
	assert.Equal(t, 500+pelicanRetentionPerModel+4, latest[PelicanProbeTarget{Group: "default", Model: "gpt-4.1"}].Score)
	// 另一个分组独立保留自己的记录与预览源码，不会被同模型的大批记录带走。
	vipLatest := latest[PelicanProbeTarget{Group: "vip", Model: "gpt-4.1"}]
	require.NotNil(t, vipLatest)
	assert.Equal(t, 30, vipLatest.Score)
	assert.Equal(t, "<svg id=\"vip\"></svg>", vipLatest.Output)
	claude := latest[PelicanProbeTarget{Group: "default", Model: "claude-opus"}]
	require.NotNil(t, claude)
	assert.Equal(t, "failed", claude.Verdict)
	assert.Equal(t, "upstream 502", claude.Error)
}

func TestSavePelicanTestResultDeduplicatesMagpieRowsAndQueriesBaseline(t *testing.T) {
	resetPelicanResults(t)

	ts, err := GetLatestPelicanTimestamp()
	require.NoError(t, err)
	assert.Zero(t, ts)

	first := &PelicanTestResult{
		ModelName:      "gpt-6-astra",
		Group:          "vip",
		Status:         "success",
		Verdict:        "healthy",
		Score:          95,
		CreatedAt:      1700001000,
		ObservedAt:     1700000500,
		Source:         PelicanSourceMagpie,
		MagpieResultId: "res-1",
		PromptHash:     "hash-a",
	}
	require.NoError(t, SavePelicanTestResult(first))
	require.NotZero(t, first.Id)

	// 同一分组/模型/题面且 MagpieResultId 或 ObservedAt 相同：跳过重复落库并回填原主键。
	dupByID := &PelicanTestResult{
		ModelName:      "gpt-6-astra",
		Group:          "vip",
		Status:         "success",
		Verdict:        "healthy",
		Score:          95,
		CreatedAt:      1700001060,
		ObservedAt:     1700000500,
		Source:         PelicanSourceMagpie,
		MagpieResultId: "res-1",
		PromptHash:     "hash-a",
	}
	require.NoError(t, SavePelicanTestResult(dupByID))
	assert.Equal(t, first.Id, dupByID.Id)
	assert.Equal(t, first.CreatedAt, dupByID.CreatedAt)

	dupByObserved := &PelicanTestResult{
		ModelName:  "gpt-6-astra",
		Group:      "vip",
		Status:     "success",
		Verdict:    "healthy",
		Score:      95,
		CreatedAt:  1700001120,
		ObservedAt: 1700000500,
		Source:     PelicanSourceMagpie,
		PromptHash: "hash-a",
	}
	require.NoError(t, SavePelicanTestResult(dupByObserved))
	assert.Equal(t, first.Id, dupByObserved.Id)

	var count int64
	require.NoError(t, DB.Model(&PelicanTestResult{}).Count(&count).Error)
	assert.Equal(t, int64(1), count)

	// 新一轮观测时间不同：正常落库。
	second := &PelicanTestResult{
		ModelName:      "gpt-6-astra",
		Group:          "vip",
		Status:         "success",
		Verdict:        "degraded",
		Score:          60,
		CreatedAt:      1700003000,
		ObservedAt:     1700002500,
		Source:         PelicanSourceMagpie,
		MagpieResultId: "res-2",
		PromptHash:     "hash-a",
	}
	require.NoError(t, SavePelicanTestResult(second))
	assert.NotEqual(t, first.Id, second.Id)

	ts, err = GetLatestPelicanTimestamp()
	require.NoError(t, err)
	assert.Equal(t, int64(1700003000), ts)

	successes, err := GetPelicanSuccessfulResults(1700002000)
	require.NoError(t, err)
	require.Len(t, successes, 1)
	assert.Equal(t, int64(1700002500), successes[0].ObservedAt)

	baseline, err := GetPelicanBaselineBefore(1700001500)
	require.NoError(t, err)
	require.Contains(t, baseline, PelicanProbeTarget{Group: "vip", Model: "gpt-6-astra"})
	assert.Equal(t, first.Id, baseline[PelicanProbeTarget{Group: "vip", Model: "gpt-6-astra"}].Id)
}

func TestGetPelicanProbeTargetsReturnsEnabledPairsInPriorityOrder(t *testing.T) {
	require.NoError(t, DB.Exec("DELETE FROM abilities").Error)
	t.Cleanup(func() { DB.Exec("DELETE FROM abilities") })

	priority := func(value int64) *int64 { return &value }
	abilities := []Ability{
		{Group: "default", Model: "gpt-4.1", ChannelId: 1, Enabled: true, Priority: priority(10)},
		{Group: "vip", Model: "gpt-4.1", ChannelId: 1, Enabled: true, Priority: priority(10)},
		// 同一组合的第二个渠道只算一条。
		{Group: "default", Model: "gpt-4.1", ChannelId: 2, Enabled: true, Priority: priority(5)},
		{Group: "default", Model: "claude-opus", ChannelId: 1, Enabled: true, Priority: priority(1)},
		{Group: "default", Model: "text-embedding-3-large", ChannelId: 1, Enabled: false, Priority: priority(20)},
	}
	for i := range abilities {
		require.NoError(t, DB.Create(&abilities[i]).Error)
	}

	targets, err := GetPelicanProbeTargets()
	require.NoError(t, err)
	assert.Equal(t, []PelicanProbeTarget{
		{Group: "default", Model: "gpt-4.1"},
		{Group: "vip", Model: "gpt-4.1"},
		{Group: "default", Model: "claude-opus"},
	}, targets)
}

func TestGetPelicanTestConfigKeepsOneModelPerGroup(t *testing.T) {
	setPelicanOption(t, PelicanTestConfigOption, `{"targets":[{"group":" vip ","model":"gpt-4.1"},{"group":"vip","model":"claude-opus"},{"group":"","model":"  "}],"interval_minutes":30,"owner_user_id":7}`)
	cfg := GetPelicanTestConfig()
	// 同一分组只留第一个模型，缺分组或模型的条目被丢掉。
	assert.Equal(t, []PelicanProbeTarget{{Group: "vip", Model: "gpt-4.1"}}, cfg.Targets)
	assert.Equal(t, 30, cfg.IntervalMinutes)
	assert.Equal(t, 7, cfg.OwnerUserId)

	// 默认空：没有配置就不探测任何组合。
	setPelicanOption(t, PelicanTestConfigOption, `{}`)
	assert.Empty(t, GetPelicanTestConfig().Targets)

	// 内容损坏时按未配置处理，而不是退回到「全都测」。
	setPelicanOption(t, PelicanTestConfigOption, `not-json`)
	assert.Empty(t, GetPelicanTestConfig().Targets)
}

func TestSavePelicanTestConfigRoundTripsTargetsAndOwner(t *testing.T) {
	require.NoError(t, DB.AutoMigrate(&Option{}))
	t.Cleanup(func() { assert.NoError(t, SavePelicanTestConfig(PelicanTestConfig{})) })

	require.NoError(t, SavePelicanTestConfig(PelicanTestConfig{
		Targets: []PelicanProbeTarget{
			{Group: " default ", Model: " gpt-4.1 "},
			{Group: "default", Model: "claude-opus"},
			{Group: "vip", Model: "gpt-4.1"},
		},
		IntervalMinutes: 15,
		OwnerUserId:     9,
	}))

	cfg := GetPelicanTestConfig()
	assert.Equal(t, []PelicanProbeTarget{
		{Group: "default", Model: "gpt-4.1"},
		{Group: "vip", Model: "gpt-4.1"},
	}, cfg.Targets)
	assert.Equal(t, 15, cfg.IntervalMinutes)
	assert.Equal(t, 9, cfg.OwnerUserId)
}

func TestGetPelicanTestHistoryFiltersByGroup(t *testing.T) {
	resetPelicanResults(t)

	for i := range 3 {
		require.NoError(t, SavePelicanTestResult(&PelicanTestResult{
			ModelName: "gpt-4.1",
			Group:     "default",
			Status:    "success",
			Verdict:   "healthy",
			Score:     90 + i,
			CreatedAt: int64(1700000000 + i),
		}))
	}
	require.NoError(t, SavePelicanTestResult(&PelicanTestResult{
		ModelName: "gpt-4.1",
		Group:     "vip",
		Status:    "success",
		Verdict:   "poor",
		Score:     20,
		CreatedAt: 1700000100,
	}))

	history, err := GetPelicanTestHistory("default", "gpt-4.1", 0)
	require.NoError(t, err)
	require.Len(t, history, 3)
	// 返回按 id 倒序，最新的在最前。
	assert.Equal(t, 92, history[0].Score)
	for _, record := range history {
		assert.Equal(t, "default", record.Group)
	}

	vipHistory, err := GetPelicanTestHistory("vip", "gpt-4.1", 5)
	require.NoError(t, err)
	require.Len(t, vipHistory, 1)
	assert.Equal(t, 20, vipHistory[0].Score)
}

func TestGetPelicanTestResultByIdReportsMissingRows(t *testing.T) {
	resetPelicanResults(t)

	saved := &PelicanTestResult{
		ModelName:  "gpt-4.1",
		Group:      "default",
		Status:     "success",
		Verdict:    "degraded",
		Score:      65,
		Dimensions: "drawing,subject",
		Output:     "<svg></svg>",
	}
	require.NoError(t, SavePelicanTestResult(saved))
	require.NotZero(t, saved.Id)

	found, err := GetPelicanTestResultById(saved.Id)
	require.NoError(t, err)
	assert.Equal(t, "<svg></svg>", found.Output)

	_, err = GetPelicanTestResultById(saved.Id + 999)
	require.Error(t, err)
	assert.True(t, IsPelicanResultMissing(err))
}

func TestSavePelicanTestConfigNormalizesTheMagpieLink(t *testing.T) {
	require.NoError(t, DB.AutoMigrate(&Option{}))
	t.Cleanup(func() { assert.NoError(t, SavePelicanTestConfig(PelicanTestConfig{})) })

	require.NoError(t, SavePelicanTestConfig(PelicanTestConfig{
		Targets: []PelicanProbeTarget{
			{Group: "default", Model: "gpt-4.1"},
			{Group: "vip", Model: "gpt-4.1"},
		},
		IntervalMinutes:       30,
		OwnerUserId:           3,
		MagpieURL:             "  http://127.0.0.1:7788/  ",
		MagpieToken:           " secret token ",
		MagpieCooldownMinutes: 0,
		MagpieDryRun:          true,
		MagpieGroups: []PelicanMagpieGroup{
			{Group: " default ", MagpieGroup: " never-stuck "},
			// 缺分组、非法 magpie 组 id、以及重复的分组条目都丢掉。
			{Group: "", MagpieGroup: "orphan"},
			{Group: "vip", MagpieGroup: ""},
			{Group: "default", MagpieGroup: "fast-lane"},
			{Group: "vip", MagpieGroup: "has space"},
		},
	}))

	cfg := GetPelicanTestConfig()
	assert.Equal(t, "http://127.0.0.1:7788", cfg.MagpieURL)
	assert.Equal(t, "secret token", cfg.MagpieToken)
	// 冷却 0 按默认 30 分钟处理：一次巡视不该给同一个分组连打多次 adjust。
	assert.Equal(t, PelicanMagpieDefaultCooldown, cfg.MagpieCooldownMinutes)
	assert.True(t, cfg.MagpieDryRun)
	assert.Equal(t, []PelicanMagpieGroup{
		{Group: "default", MagpieGroup: "never-stuck"},
	}, cfg.MagpieGroups)

	// 冷却超过上限时收回到上限，不会出现「永远等不到触发」的配置。
	cfg.MagpieCooldownMinutes = PelicanMagpieMaxCooldownMinute + 100
	require.NoError(t, SavePelicanTestConfig(cfg))
	assert.Equal(t, PelicanMagpieMaxCooldownMinute, GetPelicanTestConfig().MagpieCooldownMinutes)
}

func TestPelicanMagpieAddressAndGroupValidation(t *testing.T) {
	assert.True(t, PelicanMagpieURLValid("http://127.0.0.1:7788"))
	assert.True(t, PelicanMagpieURLValid("https://ops.example.com"))
	assert.False(t, PelicanMagpieURLValid("127.0.0.1:7788"))
	assert.False(t, PelicanMagpieURLValid("ftp://ops.example.com"))
	assert.False(t, PelicanMagpieURLValid("http://"))

	// magpie 的分组 id 会原样进 URL 与请求体：带空白或斜杠的写法一律当非法。
	assert.True(t, PelicanMagpieGroupIDValid("never-stuck"))
	assert.False(t, PelicanMagpieGroupIDValid(""))
	assert.False(t, PelicanMagpieGroupIDValid("never stuck"))
	assert.False(t, PelicanMagpieGroupIDValid("never/stuck"))
}

func TestPelicanMagpieStateRoundTripsAndIgnoresBrokenJSON(t *testing.T) {
	require.NoError(t, DB.AutoMigrate(&Option{}))
	common.OptionMapRWMutex.Lock()
	savedMap := common.OptionMap
	common.OptionMap = nil
	common.OptionMapRWMutex.Unlock()
	t.Cleanup(func() {
		common.OptionMapRWMutex.Lock()
		common.OptionMap = savedMap
		common.OptionMapRWMutex.Unlock()
		setPelicanOption(t, PelicanMagpieStateOption, "")
	})

	require.NoError(t, UpdatePelicanMagpieState("default", func(state *PelicanMagpieState) {
		state.MagpieGroup = "never-stuck"
		state.AdjustedAt = 1711111111
		state.OK = true
	}))
	states := GetPelicanMagpieStates()
	require.Contains(t, states, "default")
	assert.Equal(t, "never-stuck", states["default"].MagpieGroup)
	assert.True(t, states["default"].OK)
	assert.Equal(t, int64(1711111111), states["default"].AdjustedAt)
	// 状态按 new-api 分组记：另一个分组互不影响。
	assert.NotContains(t, states, "vip")

	// 状态损坏时按「没有状态」处理：宁可不动手，也不要拿坏数据去调 magpie。
	setPelicanOption(t, PelicanMagpieStateOption, "not-json")
	assert.Empty(t, GetPelicanMagpieStates())
}

// 复用窗口：没配就跟着联动走（开着就复用），显式 0 表示永远自己测。
func TestMagpieReuseWindowFollowsTheLinkage(t *testing.T) {
	unlinked := PelicanTestConfig{}
	require.Equal(t, 0, unlinked.MagpieReuseWindow(), "without a linkage there is nothing to reuse")

	linked := PelicanTestConfig{MagpieURL: "http://127.0.0.1:7788", MagpieToken: "t",
		MagpieGroups: []PelicanMagpieGroup{{Group: "vip", MagpieGroup: "never-stuck"}}}
	require.True(t, linked.MagpieLinked())
	require.Equal(t, PelicanMagpieDefaultReuse, linked.MagpieReuseWindow(),
		"a linked install reuses by default, so the same minute is not bought twice")

	off := 0
	linked.MagpieReuseMinutes = &off
	require.Equal(t, 0, linked.MagpieReuseWindow(), "an explicit 0 turns reuse off")

	window := 15
	linked.MagpieReuseMinutes = &window
	require.Equal(t, 15, linked.MagpieReuseWindow())

	huge := PelicanMagpieMaxCooldownMinute + 1000
	linked.MagpieReuseMinutes = &huge
	linked.normalizePelicanMagpie()
	require.Equal(t, PelicanMagpieMaxCooldownMinute, *linked.MagpieReuseMinutes, "the window is clamped")
}

func TestDeletePelicanTestResultsScopesToThePair(t *testing.T) {
	resetPelicanResults(t)
	rows := []PelicanTestResult{
		{ModelName: "gpt-4.1", Group: "default", Status: "success", CreatedAt: 100},
		{ModelName: "gpt-4.1", Group: "vip", Status: "success", CreatedAt: 101},
		{ModelName: "claude", Group: "default", Status: "success", CreatedAt: 102},
	}
	for i := range rows {
		require.NoError(t, DB.Create(&rows[i]).Error)
	}

	// 只删这一对：别的分组与别的模型都不动。
	removed, err := DeletePelicanTestResults("default", "gpt-4.1")
	require.NoError(t, err)
	assert.Equal(t, int64(1), removed)

	var left []PelicanTestResult
	require.NoError(t, DB.Find(&left).Error)
	require.Len(t, left, 2)

	// 一条一条删也要真的删掉。
	require.NoError(t, DeletePelicanTestResult(left[0].Id))
	require.NoError(t, DB.Find(&left).Error)
	require.Len(t, left, 1)

	// 两个都不给不算「全清」：直接拒绝，免得一次误操作抹掉所有历史。
	_, err = DeletePelicanTestResults("", "")
	require.Error(t, err)
	require.NoError(t, DB.Find(&left).Error)
	assert.Len(t, left, 1)
}

func TestPelicanMultiDatabaseCompatibility(t *testing.T) {
	for _, dialect := range []struct{ name, env string }{
		{"sqlite", ""},
		{"mysql", "TEST_MYSQL_DSN"},
		{"postgres", "TEST_POSTGRES_DSN"},
	} {
		t.Run(dialect.name, func(t *testing.T) {
			dsn := ""
			if dialect.env != "" {
				dsn = strings.TrimSpace(os.Getenv(dialect.env))
				if dsn == "" {
					t.Skip(dialect.env + " is not configured")
				}
			}
			t.Setenv("SQL_DSN", dsn)
			oldDB, oldPath, oldMaster, oldRedis := DB, common.SQLitePath, common.IsMasterNode, common.RedisEnabled
			oldType, oldLogType := common.MainDatabaseType(), common.LogDatabaseType()
			common.SQLitePath = filepath.Join(t.TempDir(), "pelican_compat.db")
			common.IsMasterNode = false
			common.RedisEnabled = false
			t.Cleanup(func() {
				DB, common.SQLitePath, common.IsMasterNode, common.RedisEnabled = oldDB, oldPath, oldMaster, oldRedis
				common.SetDatabaseTypes(oldType, oldLogType)
				initCol()
			})

			require.NoError(t, InitDB())
			sqlDB, err := DB.DB()
			require.NoError(t, err)
			t.Cleanup(func() { require.NoError(t, sqlDB.Close()) })

			versionQuery := "SELECT version()"
			if dialect.name == "sqlite" {
				versionQuery = "SELECT sqlite_version()"
			}
			var version string
			require.NoError(t, DB.Raw(versionQuery).Scan(&version).Error)
			t.Logf("database version (%s): %s", dialect.name, version)

			_ = DB.Migrator().DropTable(&PelicanTestResult{})
			t.Cleanup(func() { _ = DB.Migrator().DropTable(&PelicanTestResult{}) })

			// 1. Fresh AutoMigrate + pre-existing legacy row + idempotent re-migration.
			require.NoError(t, DB.AutoMigrate(&PelicanTestResult{}))
			legacy := &PelicanTestResult{
				ModelName: "legacy-model",
				Group:     "legacy",
				Status:    "success",
				Verdict:   "healthy",
				Score:     88,
				Output:    "<svg id=\"legacy\"></svg>",
				CreatedAt: 1700000010,
			}
			require.NoError(t, DB.Create(legacy).Error)
			require.NoError(t, DB.AutoMigrate(&PelicanTestResult{}))
			require.NoError(t, DB.AutoMigrate(&PelicanTestResult{}))

			loadedLegacy, err := GetPelicanTestResultById(legacy.Id)
			require.NoError(t, err)
			assert.Equal(t, "<svg id=\"legacy\"></svg>", loadedLegacy.Output)

			// 2. Per-(group, model_name) retention & output pruning across SQLite, MySQL, and PostgreSQL.
			require.NoError(t, SavePelicanTestResult(&PelicanTestResult{
				ModelName: "gpt-4.1",
				Group:     "vip",
				Status:    "success",
				Verdict:   "poor",
				Score:     35,
				Output:    "<svg id=\"vip-keep\"></svg>",
				CreatedAt: 1700000100,
			}))
			for i := range pelicanRetentionPerModel + 3 {
				require.NoError(t, SavePelicanTestResult(&PelicanTestResult{
					ModelName:  "gpt-4.1",
					Group:      "default",
					Status:     "success",
					Verdict:    "healthy",
					Score:      100 + i,
					Output:     "<svg id=\"default\"></svg>",
					CreatedAt:  int64(1700001000 + i),
					ObservedAt: int64(1700000900 + i),
					PromptHash: "hash-v1",
				}))
			}

			var defaultCount, vipCount, defaultWithOutput int64
			require.NoError(t, DB.Model(&PelicanTestResult{}).Where("model_name = ? AND "+commonGroupCol+" = ?", "gpt-4.1", "default").Count(&defaultCount).Error)
			require.NoError(t, DB.Model(&PelicanTestResult{}).Where("model_name = ? AND "+commonGroupCol+" = ?", "gpt-4.1", "vip").Count(&vipCount).Error)
			require.NoError(t, DB.Model(&PelicanTestResult{}).Where("model_name = ? AND "+commonGroupCol+" = ? AND output <> ''", "gpt-4.1", "default").Count(&defaultWithOutput).Error)
			assert.Equal(t, int64(pelicanRetentionPerModel), defaultCount)
			assert.Equal(t, int64(1), vipCount)
			assert.Equal(t, int64(pelicanPreviewRetention), defaultWithOutput)

			latest, err := GetLatestPelicanResults()
			require.NoError(t, err)
			vipRow := latest[PelicanProbeTarget{Group: "vip", Model: "gpt-4.1"}]
			require.NotNil(t, vipRow)
			assert.Equal(t, "<svg id=\"vip-keep\"></svg>", vipRow.Output)

			// 3. Magpie deduplication, timestamp, baseline, and history queries.
			magpieRow := &PelicanTestResult{
				ModelName:      "claude-sonnet",
				Group:          "pro",
				Status:         "success",
				Verdict:        "healthy",
				Score:          96,
				CreatedAt:      1700005000,
				ObservedAt:     1700004800,
				Source:         PelicanSourceMagpie,
				MagpieResultId: "mp-42",
				PromptHash:     "hash-v1",
			}
			require.NoError(t, SavePelicanTestResult(magpieRow))
			dup := *magpieRow
			dup.Id = 0
			dup.CreatedAt = 1700005060
			require.NoError(t, SavePelicanTestResult(&dup))
			assert.Equal(t, magpieRow.Id, dup.Id)

			latestTs, err := GetLatestPelicanTimestamp()
			require.NoError(t, err)
			assert.Equal(t, int64(1700005000), latestTs)

			recentSuccesses, err := GetPelicanSuccessfulResults(1700004500)
			require.NoError(t, err)
			require.Len(t, recentSuccesses, 1)
			assert.Equal(t, "pro", recentSuccesses[0].Group)
			assert.Equal(t, int64(1700004800), recentSuccesses[0].ObservedAt)

			baseline, err := GetPelicanBaselineBefore(1700000200)
			require.NoError(t, err)
			assert.Contains(t, baseline, PelicanProbeTarget{Group: "vip", Model: "gpt-4.1"})
			assert.NotContains(t, baseline, PelicanProbeTarget{Group: "pro", Model: "claude-sonnet"})

			history, err := GetPelicanTestHistory("pro", "claude-sonnet", 10)
			require.NoError(t, err)
			require.Len(t, history, 1)
			assert.Equal(t, 96, history[0].Score)

			removed, err := DeletePelicanTestResults("pro", "claude-sonnet")
			require.NoError(t, err)
			assert.Equal(t, int64(1), removed)
		})
	}
}
