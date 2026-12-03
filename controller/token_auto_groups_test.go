package controller

import (
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/QuantumNous/new-api/common"
	"github.com/QuantumNous/new-api/constant"
	"github.com/QuantumNous/new-api/i18n"
	"github.com/QuantumNous/new-api/middleware"
	"github.com/QuantumNous/new-api/model"
	"github.com/QuantumNous/new-api/setting"
	"github.com/QuantumNous/new-api/setting/operation_setting"
	"github.com/QuantumNous/new-api/setting/ratio_setting"
	"github.com/gin-gonic/gin"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func configureTokenAutoGroupsTest(t *testing.T, maxCount string, autoGroups string) {
	t.Helper()
	originalMax := setting.GetMaxTokenAutoGroups()
	originalAutoGroups := setting.AutoGroups2JsonString()
	originalUsableGroups := setting.UserUsableGroups2JSONString()
	originalRatios := ratio_setting.GroupRatio2JSONString()
	require.NoError(t, setting.UpdateMaxTokenAutoGroups(maxCount))
	require.NoError(t, setting.UpdateAutoGroupsByJsonString(autoGroups))
	require.NoError(t, setting.UpdateUserUsableGroupsByJSONString(`{"default":"Default","vip":"VIP"}`))
	require.NoError(t, ratio_setting.UpdateGroupRatioByJSONString(`{"default":1,"vip":1}`))
	t.Cleanup(func() {
		require.NoError(t, setting.UpdateMaxTokenAutoGroups(stringInt(originalMax)))
		require.NoError(t, setting.UpdateAutoGroupsByJsonString(originalAutoGroups))
		require.NoError(t, setting.UpdateUserUsableGroupsByJSONString(originalUsableGroups))
		require.NoError(t, ratio_setting.UpdateGroupRatioByJSONString(originalRatios))
	})
}

func stringInt(value int) string {
	return fmt.Sprintf("%d", value)
}

func setupTokenAutoGroupsControllerTest(t *testing.T) *model.User {
	t.Helper()
	prevMain, prevLog := common.MainDatabaseType(), common.LogDatabaseType()
	prevLogDB := model.LOG_DB
	common.SetDatabaseTypes(common.DatabaseTypeSQLite, common.DatabaseTypeSQLite)
	t.Setenv("LOG_SQL_DSN", "")
	t.Cleanup(func() {
		model.LOG_DB = prevLogDB
		common.SetDatabaseTypes(prevMain, prevLog)
	})
	db := setupTokenControllerTestDB(t)
	require.NoError(t, model.InitLogDB())
	require.NoError(t, db.AutoMigrate(&model.User{}))
	user := &model.User{
		Id:       101,
		Username: "token-auto-user",
		Password: "password",
		Group:    "default",
		Status:   common.UserStatusEnabled,
	}
	require.NoError(t, db.Create(user).Error)
	return user
}

func baseAutoTokenRequest(name string) map[string]any {
	return map[string]any{
		"name":              name,
		"expired_time":      -1,
		"remain_quota":      0,
		"unlimited_quota":   true,
		"group":             "auto",
		"cross_group_retry": true,
	}
}

func newTokenAutoGroupsAuthenticatedContext(t *testing.T, method string, target string, body any, userID int) (*gin.Context, *httptest.ResponseRecorder) {
	t.Helper()
	ctx, recorder := newAuthenticatedContext(t, method, target, body, userID)
	common.SetContextKey(ctx, constant.ContextKeyUserGroup, "default")
	return ctx, recorder
}

func TestAddTokenEmptyAutoGroupsInheritGlobalAuto(t *testing.T) {
	tests := []struct {
		name         string
		includeField bool
		value        any
	}{
		{name: "omitted"},
		{name: "null", includeField: true, value: nil},
		{name: "empty array", includeField: true, value: []string{}},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			configureTokenAutoGroupsTest(t, "5", `["default","vip"]`)
			user := setupTokenAutoGroupsControllerTest(t)
			request := baseAutoTokenRequest("create-" + test.name)
			if test.includeField {
				request["auto_groups"] = test.value
			}

			ctx, recorder := newTokenAutoGroupsAuthenticatedContext(t, http.MethodPost, "/api/token/", request, user.Id)
			AddToken(ctx)

			response := decodeAPIResponse(t, recorder)
			require.True(t, response.Success, response.Message)
			var token model.Token
			require.NoError(t, model.DB.Where("name = ?", request["name"]).First(&token).Error)
			assert.Empty(t, token.AutoGroups)
			assert.True(t, token.CrossGroupRetry)
			payload, err := common.Marshal(buildMaskedTokenResponse(&token))
			require.NoError(t, err)
			var responseData map[string]any
			require.NoError(t, common.Unmarshal(payload, &responseData))
			assert.Nil(t, responseData["auto_groups"])
		})
	}
}

func TestAddTokenPersistsOrderedAutoGroupsSnapshot(t *testing.T) {
	configureTokenAutoGroupsTest(t, "5", `["default","vip"]`)
	user := setupTokenAutoGroupsControllerTest(t)
	request := baseAutoTokenRequest("ordered-snapshot")
	request["auto_groups"] = []string{"vip", "default"}

	ctx, recorder := newTokenAutoGroupsAuthenticatedContext(t, http.MethodPost, "/api/token/", request, user.Id)
	AddToken(ctx)
	require.True(t, decodeAPIResponse(t, recorder).Success)

	var token model.Token
	require.NoError(t, model.DB.Where("name = ?", "ordered-snapshot").First(&token).Error)
	assert.JSONEq(t, `["vip","default"]`, token.AutoGroups)

	getCtx, getRecorder := newTokenAutoGroupsAuthenticatedContext(t, http.MethodGet, "/api/token/"+stringInt(token.Id), nil, user.Id)
	getCtx.Params = append(getCtx.Params, gin.Param{Key: "id", Value: stringInt(token.Id)})
	GetToken(getCtx)
	getResponse := decodeAPIResponse(t, getRecorder)
	require.True(t, getResponse.Success)
	var data struct {
		AutoGroups []string `json:"auto_groups"`
	}
	require.NoError(t, common.Unmarshal(getResponse.Data, &data))
	assert.Equal(t, []string{"vip", "default"}, data.AutoGroups)
}

func TestUpdateTokenAutoGroupsTriStateAndNonAutoCleanup(t *testing.T) {
	tests := []struct {
		name               string
		includeField       bool
		value              any
		group              string
		expectedAutoGroups string
		expectedRetry      bool
	}{
		{name: "omitted preserves", group: "auto", expectedAutoGroups: `["vip","default"]`, expectedRetry: true},
		{name: "null inherits", includeField: true, value: nil, group: "auto", expectedRetry: true},
		{name: "empty inherits", includeField: true, value: []string{}, group: "auto", expectedRetry: true},
		{name: "non auto clears and disables retry", includeField: true, value: []string{"vip"}, group: "default"},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			configureTokenAutoGroupsTest(t, "5", `["default","vip"]`)
			user := setupTokenAutoGroupsControllerTest(t)
			token := seedToken(t, model.DB, user.Id, "update-auto", "update-auto-key")
			token.Group = "auto"
			token.CrossGroupRetry = true
			require.NoError(t, token.SetAutoGroups([]string{"vip", "default"}))
			require.NoError(t, model.DB.Save(token).Error)

			request := baseAutoTokenRequest("updated-auto")
			request["id"] = token.Id
			request["status"] = common.TokenStatusEnabled
			request["group"] = test.group
			if test.includeField {
				request["auto_groups"] = test.value
			}
			ctx, recorder := newTokenAutoGroupsAuthenticatedContext(t, http.MethodPut, "/api/token/", request, user.Id)
			UpdateToken(ctx)
			response := decodeAPIResponse(t, recorder)
			require.True(t, response.Success, response.Message)

			var updated model.Token
			require.NoError(t, model.DB.First(&updated, token.Id).Error)
			if test.expectedAutoGroups == "" {
				assert.Empty(t, updated.AutoGroups)
			} else {
				assert.JSONEq(t, test.expectedAutoGroups, updated.AutoGroups)
			}
			assert.Equal(t, test.expectedRetry, updated.CrossGroupRetry)
		})
	}
}

func TestAddTokenRejectsInvalidAutoGroups(t *testing.T) {
	tests := []struct {
		name     string
		maxCount string
		groups   []string
	}{
		{name: "over limit", maxCount: "1", groups: []string{"default", "vip"}},
		{name: "duplicate", maxCount: "5", groups: []string{"default", "default"}},
		{name: "auto pseudo group", maxCount: "5", groups: []string{"auto"}},
		{name: "unavailable", maxCount: "5", groups: []string{"missing"}},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			configureTokenAutoGroupsTest(t, test.maxCount, `["default","vip"]`)
			user := setupTokenAutoGroupsControllerTest(t)
			request := baseAutoTokenRequest("invalid-" + test.name)
			request["auto_groups"] = test.groups

			ctx, recorder := newTokenAutoGroupsAuthenticatedContext(t, http.MethodPost, "/api/token/", request, user.Id)
			AddToken(ctx)

			response := decodeAPIResponse(t, recorder)
			assert.False(t, response.Success)
			var count int64
			require.NoError(t, model.DB.Model(&model.Token{}).Count(&count).Error)
			assert.Zero(t, count)
		})
	}
}

func TestGetTokenAutoGroupsReturnsFullFilteredGlobalOrderAndLimit(t *testing.T) {
	configureTokenAutoGroupsTest(t, "1", `["vip","missing","default"]`)
	user := setupTokenAutoGroupsControllerTest(t)

	ctx, recorder := newTokenAutoGroupsAuthenticatedContext(t, http.MethodGet, "/api/token/auto-groups", nil, user.Id)
	GetTokenAutoGroups(ctx)

	response := decodeAPIResponse(t, recorder)
	require.True(t, response.Success, response.Message)
	var data struct {
		Groups   []string `json:"groups"`
		MaxCount int      `json:"max_count"`
	}
	require.NoError(t, common.Unmarshal(response.Data, &data))
	assert.Equal(t, []string{"vip", "default"}, data.Groups)
	assert.Equal(t, 1, data.MaxCount)
}

func TestTokenMultiplierLimitCRUDAndValidation(t *testing.T) {
	configureTokenAutoGroupsTest(t, "5", `["default","vip"]`)
	user := setupTokenAutoGroupsControllerTest(t)

	for _, invalid := range []struct {
		name string
		body map[string]any
	}{
		{
			name: "enabled without max_group_ratio",
			body: map[string]any{"name": "bad-1", "expired_time": -1, "unlimited_quota": true, "ratio_limit_enabled": true},
		},
		{
			name: "negative max_group_ratio",
			body: map[string]any{"name": "bad-2", "expired_time": -1, "unlimited_quota": true, "ratio_limit_enabled": true, "max_group_ratio": -0.01},
		},
		{
			name: "over maximum max_group_ratio",
			body: map[string]any{"name": "bad-3", "expired_time": -1, "unlimited_quota": true, "ratio_limit_enabled": true, "max_group_ratio": 1_000_001.0},
		},
	} {
		t.Run(invalid.name, func(t *testing.T) {
			ctx, recorder := newTokenAutoGroupsAuthenticatedContext(t, http.MethodPost, "/api/token/", invalid.body, user.Id)
			AddToken(ctx)
			resp := decodeAPIResponse(t, recorder)
			assert.False(t, resp.Success)
		})
	}

	// Create token with multiplier limit enabled (1.25x), including 0x free-tier support
	createBody := baseAutoTokenRequest("ratio-capped")
	createBody["ratio_limit_enabled"] = true
	createBody["max_group_ratio"] = 1.2567894
	ctx, recorder := newTokenAutoGroupsAuthenticatedContext(t, http.MethodPost, "/api/token/", createBody, user.Id)
	AddToken(ctx)
	require.True(t, decodeAPIResponse(t, recorder).Success)

	var created model.Token
	require.NoError(t, model.DB.Where("name = ?", "ratio-capped").First(&created).Error)
	assert.True(t, created.RatioLimitEnabled)
	assert.InDelta(t, 1.256789, created.MaxGroupRatio, 1e-6)

	// Verify /api/usage/token exposes ratio_limit_enabled and max_group_ratio
	usageRecorder := httptest.NewRecorder()
	usageCtx, _ := gin.CreateTestContext(usageRecorder)
	usageCtx.Request = httptest.NewRequest(http.MethodGet, "/api/usage/token/", nil)
	usageCtx.Request.Header.Set("Authorization", "Bearer sk-"+created.Key)
	GetTokenUsage(usageCtx)
	assert.Equal(t, http.StatusOK, usageRecorder.Code)
	var usageResp struct {
		Code bool           `json:"code"`
		Data map[string]any `json:"data"`
	}
	require.NoError(t, common.Unmarshal(usageRecorder.Body.Bytes(), &usageResp))
	assert.True(t, usageResp.Code)
	assert.Equal(t, true, usageResp.Data["ratio_limit_enabled"])
	assert.InDelta(t, 1.256789, usageResp.Data["max_group_ratio"], 1e-6)

	// Toggling ratio_limit_enabled off clears max_group_ratio to 0 and records audit changed_fields
	updateBody := baseAutoTokenRequest("ratio-capped")
	updateBody["id"] = created.Id
	updateBody["status"] = common.TokenStatusEnabled
	updateBody["ratio_limit_enabled"] = false
	updateBody["max_group_ratio"] = 99
	updateCtx, updateRecorder := newTokenAutoGroupsAuthenticatedContext(t, http.MethodPut, "/api/token/", updateBody, user.Id)
	auditParams := tokenAuditParams(updateCtx)
	UpdateToken(updateCtx)
	require.True(t, decodeAPIResponse(t, updateRecorder).Success)

	var updated model.Token
	require.NoError(t, model.DB.First(&updated, created.Id).Error)
	assert.False(t, updated.RatioLimitEnabled)
	assert.Zero(t, updated.MaxGroupRatio)
	assert.Contains(t, auditParams["changed_fields"], "ratio_limit_enabled")
	assert.Contains(t, auditParams["changed_fields"], "max_group_ratio")
}

func TestTokenMultiplierLimitRuntimeEnforcement(t *testing.T) {
	require.NoError(t, i18n.Init())
	configureTokenAutoGroupsTest(t, "2", `["vip","default","economy"]`)
	require.NoError(t, setting.UpdateUserUsableGroupsByJSONString(`{"economy":"Economy","default":"Default","vip":"VIP","auto":"Auto"}`))
	require.NoError(t, ratio_setting.UpdateGroupRatioByJSONString(`{"economy":0.5,"default":1,"vip":2}`))

	prevMemCache := common.MemoryCacheEnabled
	prevSelfUse := operation_setting.SelfUseModeEnabled
	common.MemoryCacheEnabled = true
	operation_setting.SelfUseModeEnabled = true
	t.Cleanup(func() {
		common.MemoryCacheEnabled = prevMemCache
		operation_setting.SelfUseModeEnabled = prevSelfUse
	})

	user := setupTokenAutoGroupsControllerTest(t)
	require.NoError(t, model.DB.AutoMigrate(&model.Channel{}, &model.Ability{}))
	weight := uint(100)
	priority := int64(10)
	for _, spec := range []struct {
		id    int
		group string
		model string
	}{
		{4101, "vip", "shared-model"},
		{4102, "vip", "vip-only-model"},
		{4103, "default", "shared-model"},
		{4104, "economy", "shared-model"},
	} {
		ch := &model.Channel{
			Id: spec.id, Type: constant.ChannelTypeOpenAI, Key: "sk-test",
			Status: common.ChannelStatusEnabled, Name: fmt.Sprintf("ch-%d", spec.id),
			Weight: &weight, Priority: &priority, Models: spec.model, Group: spec.group,
		}
		require.NoError(t, model.DB.Create(ch).Error)
		require.NoError(t, ch.AddAbilities(model.DB))
	}
	model.InitChannelCache()

	runMiddlewareChain := func(tokenKey, method, target, body string) (*gin.Context, *httptest.ResponseRecorder) {
		recorder := httptest.NewRecorder()
		c, router := gin.CreateTestContext(recorder)
		router.Any("/*path", middleware.TokenAuth(), middleware.Distribute(), func(ctx *gin.Context) {
			ctx.JSON(http.StatusOK, gin.H{
				"channel_id": common.GetContextKeyInt(ctx, constant.ContextKeyChannelId),
				"auto_group": common.GetContextKeyString(ctx, constant.ContextKeyAutoGroup),
			})
		})
		req := httptest.NewRequest(method, target, strings.NewReader(body))
		req.Header.Set("Authorization", "Bearer sk-"+tokenKey)
		req.Header.Set("Content-Type", "application/json")
		c.Request = req
		router.ServeHTTP(recorder, req)
		return c, recorder
	}

	// 1. Fixed group token ("vip" = 2x) with max_group_ratio = 1.0 -> paused with 403 Forbidden
	fixedToken := &model.Token{
		UserId: user.Id, Name: "fixed-vip-capped", Key: "fixedvipcappedkey123456",
		Status: common.TokenStatusEnabled, ExpiredTime: -1, UnlimitedQuota: true,
		Group: "vip", RatioLimitEnabled: true, MaxGroupRatio: 1.0,
	}
	require.NoError(t, model.DB.Create(fixedToken).Error)
	_, rec := runMiddlewareChain(fixedToken.Key, http.MethodPost, "/v1/chat/completions", `{"model":"shared-model"}`)
	assert.Equal(t, http.StatusForbidden, rec.Code, rec.Body.String())
	assert.Contains(t, rec.Body.String(), "access_denied")

	// Toggling ratio_limit_enabled off immediately restores normal 200 access
	fixedToken.RatioLimitEnabled = false
	fixedToken.MaxGroupRatio = 0
	require.NoError(t, fixedToken.Update())
	_, rec = runMiddlewareChain(fixedToken.Key, http.MethodPost, "/v1/chat/completions", `{"model":"shared-model"}`)
	assert.Equal(t, http.StatusOK, rec.Code, rec.Body.String())

	// 2. Inherited-user-group token (token.Group == "") when user's group ("default" = 1x) > max_group_ratio (0.5x) -> paused with 403
	inheritedToken := &model.Token{
		UserId: user.Id, Name: "inherited-capped", Key: "inheritedcappedkey123456",
		Status: common.TokenStatusEnabled, ExpiredTime: -1, UnlimitedQuota: true,
		Group: "", RatioLimitEnabled: true, MaxGroupRatio: 0.5,
	}
	require.NoError(t, model.DB.Create(inheritedToken).Error)
	_, rec = runMiddlewareChain(inheritedToken.Key, http.MethodPost, "/v1/chat/completions", `{"model":"shared-model"}`)
	assert.Equal(t, http.StatusForbidden, rec.Code, rec.Body.String())

	// 3. Auto token with max_group_ratio = 1.0 skips "vip" (2x) and dispatches to "default" (1x)
	autoToken := &model.Token{
		UserId: user.Id, Name: "auto-capped-1x", Key: "autocapped1xkey12345678",
		Status: common.TokenStatusEnabled, ExpiredTime: -1, UnlimitedQuota: true,
		Group: "auto", CrossGroupRetry: true, RatioLimitEnabled: true, MaxGroupRatio: 1.0,
	}
	require.NoError(t, model.DB.Create(autoToken).Error)
	_, rec = runMiddlewareChain(autoToken.Key, http.MethodPost, "/v1/chat/completions", `{"model":"shared-model"}`)
	assert.Equal(t, http.StatusOK, rec.Code, rec.Body.String())
	assert.Contains(t, rec.Body.String(), `"channel_id":4103`)
	assert.Contains(t, rec.Body.String(), `"auto_group":"default"`)

	// Verify /v1/models for the capped auto token omits vip-only-model
	modelsRec := httptest.NewRecorder()
	_, modelsRouter := gin.CreateTestContext(modelsRec)
	modelsRouter.GET("/v1/models", middleware.TokenAuth(), func(ctx *gin.Context) {
		ListModels(ctx, constant.ChannelTypeOpenAI)
	})
	modelsReq := httptest.NewRequest(http.MethodGet, "/v1/models", nil)
	modelsReq.Header.Set("Authorization", "Bearer sk-"+autoToken.Key)
	modelsRouter.ServeHTTP(modelsRec, modelsReq)
	assert.Equal(t, http.StatusOK, modelsRec.Code)
	assert.Contains(t, modelsRec.Body.String(), "shared-model")
	assert.NotContains(t, modelsRec.Body.String(), "vip-only-model")

	// 4. Auto token whose candidate groups ALL exceed max_group_ratio (0.2x) -> 403 Forbidden
	strictAutoToken := &model.Token{
		UserId: user.Id, Name: "auto-capped-02x", Key: "autocapped02xkey1234567",
		Status: common.TokenStatusEnabled, ExpiredTime: -1, UnlimitedQuota: true,
		Group: "auto", CrossGroupRetry: true, RatioLimitEnabled: true, MaxGroupRatio: 0.2,
	}
	require.NoError(t, model.DB.Create(strictAutoToken).Error)
	_, rec = runMiddlewareChain(strictAutoToken.Key, http.MethodPost, "/v1/chat/completions", `{"model":"shared-model"}`)
	assert.Equal(t, http.StatusForbidden, rec.Code, rec.Body.String())
	assert.Contains(t, rec.Body.String(), "access_denied")
}
