package service

import (
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/QuantumNous/new-api/common"
	"github.com/QuantumNous/new-api/constant"
	"github.com/QuantumNous/new-api/model"
	"github.com/QuantumNous/new-api/relaykit/types"
	"github.com/QuantumNous/new-api/setting"
	"github.com/QuantumNous/new-api/setting/ratio_setting"
	"github.com/gin-gonic/gin"
	"github.com/glebarez/sqlite"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"gorm.io/gorm"
)

func setupChannelSelectAutoGroupsTest(t *testing.T) *gorm.DB {
	t.Helper()

	originalDB := model.DB
	originalMemoryCacheEnabled := common.MemoryCacheEnabled
	originalRetryTimes := common.RetryTimes
	originalAutoGroups := setting.AutoGroups2JsonString()
	originalUsableGroups := setting.UserUsableGroups2JSONString()
	originalGroupRatios := ratio_setting.GroupRatio2JSONString()
	originalMaxTokenAutoGroups := setting.GetMaxTokenAutoGroups()

	dsn := fmt.Sprintf("file:%s?mode=memory&cache=shared", strings.ReplaceAll(t.Name(), "/", "_"))
	db, err := gorm.Open(sqlite.Open(dsn), &gorm.Config{})
	require.NoError(t, err)
	require.NoError(t, db.AutoMigrate(&model.Channel{}, &model.Ability{}))
	model.DB = db
	common.MemoryCacheEnabled = true
	common.RetryTimes = 0

	require.NoError(t, setting.UpdateAutoGroupsByJsonString(`[]`))
	require.NoError(t, setting.UpdateUserUsableGroupsByJSONString(`{"default":"Default","vip":"VIP"}`))
	require.NoError(t, ratio_setting.UpdateGroupRatioByJSONString(`{"default":1,"vip":2}`))
	require.NoError(t, setting.UpdateMaxTokenAutoGroups("2"))

	t.Cleanup(func() {
		ResetAutoGroupHealthForTest()
		model.DB = originalDB
		common.MemoryCacheEnabled = originalMemoryCacheEnabled
		common.RetryTimes = originalRetryTimes
		require.NoError(t, setting.UpdateAutoGroupsByJsonString(originalAutoGroups))
		require.NoError(t, setting.UpdateUserUsableGroupsByJSONString(originalUsableGroups))
		require.NoError(t, ratio_setting.UpdateGroupRatioByJSONString(originalGroupRatios))
		require.NoError(t, setting.UpdateMaxTokenAutoGroups(fmt.Sprintf("%d", originalMaxTokenAutoGroups)))

		if originalMemoryCacheEnabled && originalDB != nil &&
			originalDB.Migrator().HasTable(&model.Channel{}) && originalDB.Migrator().HasTable(&model.Ability{}) {
			model.InitChannelCache()
		}
		sqlDB, err := db.DB()
		if err == nil {
			require.NoError(t, sqlDB.Close())
		}
	})

	return db
}

func createChannelSelectAutoGroupsChannel(t *testing.T, db *gorm.DB, id int, group, modelName string) {
	t.Helper()
	createChannelSelectAutoGroupsChannelWithPriority(t, db, id, group, modelName, 0)
}

func createChannelSelectAutoGroupsChannelWithPriority(t *testing.T, db *gorm.DB, id int, group, modelName string, priority int64) {
	t.Helper()
	weight := uint(100)
	require.NoError(t, db.Create(&model.Channel{
		Id:       id,
		Type:     constant.ChannelTypeOpenAI,
		Key:      fmt.Sprintf("key-%d", id),
		Status:   common.ChannelStatusEnabled,
		Name:     fmt.Sprintf("channel-%d", id),
		Weight:   &weight,
		Models:   modelName,
		Group:    group,
		Priority: &priority,
	}).Error)
	require.NoError(t, db.Create(&model.Ability{
		Group:     group,
		Model:     modelName,
		ChannelId: id,
		Enabled:   true,
		Priority:  &priority,
		Weight:    weight,
	}).Error)
}

func TestCacheGetRandomSatisfiedChannelUsesTokenAutoGroupsWhenGlobalAutoIsEmpty(t *testing.T) {
	db := setupChannelSelectAutoGroupsTest(t)
	const modelName = "auto-groups-runtime-model"
	createChannelSelectAutoGroupsChannel(t, db, 2101, "vip", modelName)
	createChannelSelectAutoGroupsChannel(t, db, 2102, "default", modelName)
	model.InitChannelCache()

	gin.SetMode(gin.TestMode)
	ctx, _ := gin.CreateTestContext(httptest.NewRecorder())
	common.SetContextKey(ctx, constant.ContextKeyUserGroup, "default")
	common.SetContextKey(ctx, constant.ContextKeyTokenAutoGroups, []string{"vip", "default"})
	common.SetContextKey(ctx, constant.ContextKeyTokenCrossGroupRetry, true)

	retry := 0
	param := &RetryParam{
		Ctx:         ctx,
		TokenGroup:  "auto",
		ModelName:   modelName,
		RequestPath: "/v1/chat/completions",
		Retry:       &retry,
	}

	first, selectedGroup, err := CacheGetRandomSatisfiedChannel(param)
	require.NoError(t, err)
	require.NotNil(t, first)
	assert.Equal(t, 2101, first.Id)
	assert.Equal(t, "vip", selectedGroup)
	assert.Equal(t, "vip", common.GetContextKeyString(ctx, constant.ContextKeyAutoGroup))
	assert.Empty(t, setting.GetAutoGroups(), "the selection must not depend on the global Auto list")

	param.IncreaseRetry()
	second, selectedGroup, err := CacheGetRandomSatisfiedChannel(param)
	require.NoError(t, err)
	require.NotNil(t, second)
	assert.Equal(t, 2102, second.Id)
	assert.Equal(t, "default", selectedGroup)
	assert.Equal(t, "default", common.GetContextKeyString(ctx, constant.ContextKeyAutoGroup))
}

func TestAutoCrossGroupFailoverSkipsExhaustedAndTimedOutGroupsWithoutSpinning(t *testing.T) {
	db := setupChannelSelectAutoGroupsTest(t)
	ResetAutoGroupHealthForTest()
	require.NoError(t, setting.UpdateUserUsableGroupsByJSONString(`{"g1":"G1","g2":"G2","g3":"G3"}`))
	require.NoError(t, ratio_setting.UpdateGroupRatioByJSONString(`{"g1":1,"g2":1,"g3":1}`))
	require.NoError(t, setting.UpdateMaxTokenAutoGroups("3"))

	t.Run("single-channel failing group switches on first retry even with high RetryTimes", func(t *testing.T) {
		ResetAutoGroupHealthForTest()
		const modelName = "auto-single-channel-failover"
		createChannelSelectAutoGroupsChannel(t, db, 3101, "g1", modelName)
		createChannelSelectAutoGroupsChannel(t, db, 3102, "g2", modelName)
		model.InitChannelCache()
		common.RetryTimes = 5

		gin.SetMode(gin.TestMode)
		ctx, _ := gin.CreateTestContext(httptest.NewRecorder())
		ctx.Request = httptest.NewRequest(http.MethodPost, "/v1/chat/completions", nil)
		common.SetContextKey(ctx, constant.ContextKeyUserGroup, "g1")
		common.SetContextKey(ctx, constant.ContextKeyTokenAutoGroups, []string{"g1", "g2"})
		common.SetContextKey(ctx, constant.ContextKeyTokenCrossGroupRetry, true)

		first, firstGroup, selErr := SelectChannelForRequest(ctx, modelName, &RetryParam{
			Ctx: ctx, TokenGroup: "auto", ModelName: modelName,
		})
		require.Nil(t, selErr)
		require.NotNil(t, first)
		assert.Equal(t, 3101, first.Id)
		assert.Equal(t, "g1", firstGroup)

		retryParam := &RetryParam{Ctx: ctx, TokenGroup: "auto", ModelName: modelName, Retry: common.GetPointer(0)}
		upstream429 := types.NewOpenAIError(errors.New("rate limited"), types.ErrorCodeBadResponseStatusCode, http.StatusTooManyRequests)

		var tried []int
		for ; retryParam.GetRetry() <= common.RetryTimes; retryParam.IncreaseRetry() {
			var ch *model.Channel
			var group string
			if len(tried) == 0 {
				ch, group = first, firstGroup
			} else {
				var err error
				ch, group, err = CacheGetRandomSatisfiedChannel(retryParam)
				require.NoError(t, err)
				if ch == nil {
					break
				}
			}
			RequestPolicy(ctx).BeginAttempt(ch, group)
			AppendUsedChannel(ctx, ch.Id)
			tried = append(tried, ch.Id)
			decision := DecideRelayRetry(ctx, upstream429, common.RetryTimes-retryParam.GetRetry())
			RecordPolicyFailure(ctx, ch.Id, upstream429, decision)
			if decision.Action != "retry" {
				break
			}
		}

		assert.Equal(t, []int{3101, 3102, 3101, 3102, 3101, 3102}, tried, "must switch group on every retry without spinning in g1, and alternate up to maxAutoTotalAttempts")
		events := RequestPolicy(ctx).Events()
		require.NotEmpty(t, events)
		assert.Equal(t, "attempt_budget_exhausted", events[len(events)-1].Decision.Reason)
	})

	t.Run("single pool channel in codex-plus retries full RetryTimes budget on 502 when trailing auto groups lack model", func(t *testing.T) {
		ResetAutoGroupHealthForTest()
		const modelName = "gpt-6.2-sol"
		createChannelSelectAutoGroupsChannel(t, db, 6, "g1", modelName)
		createChannelSelectAutoGroupsChannel(t, db, 3199, "g2", "claude-only-model")
		model.InitChannelCache()
		common.RetryTimes = 3

		gin.SetMode(gin.TestMode)
		ctx, _ := gin.CreateTestContext(httptest.NewRecorder())
		ctx.Request = httptest.NewRequest(http.MethodPost, "/v1/responses", nil)
		ctx.Set("original_model", modelName)
		common.SetContextKey(ctx, constant.ContextKeyUserGroup, "g1")
		common.SetContextKey(ctx, constant.ContextKeyTokenAutoGroups, []string{"g1", "g2", "g3"})
		common.SetContextKey(ctx, constant.ContextKeyTokenCrossGroupRetry, true)

		first, firstGroup, selErr := SelectChannelForRequest(ctx, modelName, &RetryParam{
			Ctx: ctx, TokenGroup: "auto", ModelName: modelName,
		})
		require.Nil(t, selErr)
		require.NotNil(t, first)
		assert.Equal(t, 6, first.Id)
		assert.Equal(t, "g1", firstGroup)

		retryParam := &RetryParam{Ctx: ctx, TokenGroup: "auto", ModelName: modelName, Retry: common.GetPointer(0)}
		upstream502 := types.NewOpenAIError(errors.New("Upstream request failed"), types.ErrorCodeBadResponseStatusCode, http.StatusBadGateway)

		var tried []int
		for ; retryParam.GetRetry() <= common.RetryTimes; retryParam.IncreaseRetry() {
			var ch *model.Channel
			var group string
			if len(tried) == 0 {
				ch, group = first, firstGroup
			} else {
				var err error
				ch, group, err = CacheGetRandomSatisfiedChannel(retryParam)
				require.NoError(t, err)
				if ch == nil {
					break
				}
			}
			RequestPolicy(ctx).BeginAttempt(ch, group)
			AppendUsedChannel(ctx, ch.Id)
			tried = append(tried, ch.Id)
			decision := DecideRelayRetry(ctx, upstream502, common.RetryTimes-retryParam.GetRetry())
			RecordPolicyFailure(ctx, ch.Id, upstream502, decision)
			if decision.Action != "retry" {
				break
			}
		}

		assert.Equal(t, []int{6, 6, 6, 6}, tried, "single pool channel must retry RetryTimes+1 attempts instead of aborting after 1 attempt")
		events := RequestPolicy(ctx).Events()
		require.NotEmpty(t, events)
		assert.Equal(t, PolicyDecision{Action: "stop", Reason: "attempt_budget_exhausted", Source: "global"}, events[len(events)-1].Decision)
	})

	t.Run("multi-channel primary group wraps back to untried sibling channels on 502 when trailing auto groups lack model", func(t *testing.T) {
		ResetAutoGroupHealthForTest()
		const modelName = "gpt-5.4-responses"
		createChannelSelectAutoGroupsChannelWithPriority(t, db, 3301, "g1", modelName, 10)
		createChannelSelectAutoGroupsChannelWithPriority(t, db, 3302, "g1", modelName, 5)
		createChannelSelectAutoGroupsChannelWithPriority(t, db, 3303, "g1", modelName, 1)
		model.InitChannelCache()
		common.RetryTimes = 2

		gin.SetMode(gin.TestMode)
		ctx, _ := gin.CreateTestContext(httptest.NewRecorder())
		ctx.Request = httptest.NewRequest(http.MethodPost, "/v1/responses", nil)
		ctx.Set("original_model", modelName)
		common.SetContextKey(ctx, constant.ContextKeyUserGroup, "g1")
		common.SetContextKey(ctx, constant.ContextKeyTokenAutoGroups, []string{"g1", "g2", "g3"})
		common.SetContextKey(ctx, constant.ContextKeyTokenCrossGroupRetry, true)

		first, firstGroup, selErr := SelectChannelForRequest(ctx, modelName, &RetryParam{
			Ctx: ctx, TokenGroup: "auto", ModelName: modelName,
		})
		require.Nil(t, selErr)
		require.NotNil(t, first)

		retryParam := &RetryParam{Ctx: ctx, TokenGroup: "auto", ModelName: modelName, Retry: common.GetPointer(0)}
		upstream502 := types.NewOpenAIError(errors.New("Upstream request failed"), types.ErrorCodeBadResponseStatusCode, http.StatusBadGateway)

		var tried []int
		for ; retryParam.GetRetry() <= common.RetryTimes; retryParam.IncreaseRetry() {
			var ch *model.Channel
			var group string
			if len(tried) == 0 {
				ch, group = first, firstGroup
			} else {
				var err error
				ch, group, err = CacheGetRandomSatisfiedChannel(retryParam)
				require.NoError(t, err)
				if ch == nil {
					break
				}
			}
			RequestPolicy(ctx).BeginAttempt(ch, group)
			AppendUsedChannel(ctx, ch.Id)
			tried = append(tried, ch.Id)
			decision := DecideRelayRetry(ctx, upstream502, common.RetryTimes-retryParam.GetRetry())
			RecordPolicyFailure(ctx, ch.Id, upstream502, decision)
			if decision.Action != "retry" {
				break
			}
		}

		assert.Equal(t, []int{3301, 3302, 3303}, tried, "must wrap back to g1's remaining untried channels when g2/g3 lack the model")
	})

	t.Run("severe 502 or transport failure switches group immediately and cools down broken group", func(t *testing.T) {
		ResetAutoGroupHealthForTest()
		const modelName = "auto-severe-failover"
		createChannelSelectAutoGroupsChannelWithPriority(t, db, 3201, "g1", modelName, 10)
		createChannelSelectAutoGroupsChannelWithPriority(t, db, 3202, "g1", modelName, 5)
		createChannelSelectAutoGroupsChannelWithPriority(t, db, 3203, "g2", modelName, 10)
		model.InitChannelCache()
		common.RetryTimes = 5

		gin.SetMode(gin.TestMode)
		ctx, _ := gin.CreateTestContext(httptest.NewRecorder())
		ctx.Request = httptest.NewRequest(http.MethodPost, "/v1/chat/completions", nil)
		ctx.Set("original_model", modelName)
		common.SetContextKey(ctx, constant.ContextKeyUserGroup, "g1")
		common.SetContextKey(ctx, constant.ContextKeyTokenAutoGroups, []string{"g1", "g2"})
		common.SetContextKey(ctx, constant.ContextKeyTokenCrossGroupRetry, true)

		first, firstGroup, selErr := SelectChannelForRequest(ctx, modelName, &RetryParam{
			Ctx: ctx, TokenGroup: "auto", ModelName: modelName,
		})
		require.Nil(t, selErr)
		require.NotNil(t, first)
		assert.Equal(t, 3201, first.Id)
		assert.Equal(t, "g1", firstGroup)

		RequestPolicy(ctx).BeginAttempt(first, firstGroup)
		AppendUsedChannel(ctx, first.Id)
		badGatewayErr := types.NewOpenAIError(errors.New("upstream 502"), types.ErrorCodeBadResponseStatusCode, http.StatusBadGateway)
		decision := DecideRelayRetry(ctx, badGatewayErr, common.RetryTimes)
		require.Equal(t, "retry", decision.Action)
		RecordPolicyFailure(ctx, first.Id, badGatewayErr, decision)

		retryParam := &RetryParam{Ctx: ctx, TokenGroup: "auto", ModelName: modelName, Retry: common.GetPointer(1)}
		second, secondGroup, err := CacheGetRandomSatisfiedChannel(retryParam)
		require.NoError(t, err)
		require.NotNil(t, second)
		assert.Equal(t, "g2", secondGroup, "severe 502 failure must switch immediately to g2 instead of retrying g1's second channel")
		assert.Equal(t, 3203, second.Id)

		// Next independent request should bypass cooled-down g1 on its very first attempt.
		nextCtx, _ := gin.CreateTestContext(httptest.NewRecorder())
		nextCtx.Request = httptest.NewRequest(http.MethodPost, "/v1/chat/completions", nil)
		nextCtx.Set("original_model", modelName)
		common.SetContextKey(nextCtx, constant.ContextKeyUserGroup, "g1")
		common.SetContextKey(nextCtx, constant.ContextKeyTokenAutoGroups, []string{"g1", "g2"})
		common.SetContextKey(nextCtx, constant.ContextKeyTokenCrossGroupRetry, true)

		nextFirst, nextGroup, nextSelErr := SelectChannelForRequest(nextCtx, modelName, &RetryParam{
			Ctx: nextCtx, TokenGroup: "auto", ModelName: modelName,
		})
		require.Nil(t, nextSelErr)
		require.NotNil(t, nextFirst)
		assert.Equal(t, "g2", nextGroup, "cooled-down g1 should be deprioritized behind healthy g2")
		assert.Equal(t, 3203, nextFirst.Id)

		// Even if all groups enter cooldown, fallback still keeps groups reachable ordered by earliest recovery.
		base := time.Now()
		RecordAutoGroupFailureAt("g1", modelName, true, base)
		RecordAutoGroupFailureAt("g1", modelName, true, base.Add(time.Second))
		RecordAutoGroupFailureAt("g2", modelName, true, base)
		assert.Equal(t, []string{"g2", "g1"}, OrderAutoGroupsByHealthAt([]string{"g1", "g2"}, modelName, base.Add(2*time.Second)))

		// Recovery on g1 restores primary configured order.
		RecordAutoGroupSuccess("g1", modelName)
		RecordAutoGroupSuccess("g2", modelName)
		assert.Equal(t, []string{"g1", "g2"}, OrderAutoGroupsByHealthAt([]string{"g1", "g2"}, modelName, base.Add(3*time.Second)))
	})
}
