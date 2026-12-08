package service

import (
	"errors"
	"fmt"
	"net/http"
	"slices"
	"strconv"

	"github.com/QuantumNous/new-api/common"
	"github.com/QuantumNous/new-api/constant"
	"github.com/QuantumNous/new-api/dto"
	"github.com/QuantumNous/new-api/i18n"
	"github.com/QuantumNous/new-api/logger"
	"github.com/QuantumNous/new-api/model"
	"github.com/QuantumNous/new-api/pkg/jsplugin"
	"github.com/QuantumNous/new-api/relaykit/types"
	"github.com/gin-gonic/gin"
)

func GetChannelConstraints(c *gin.Context) *dto.ChannelConstraints {
	if c == nil {
		return &dto.ChannelConstraints{}
	}
	if existing, ok := common.GetContextKeyType[*dto.ChannelConstraints](c, constant.ContextKeyChannelConstraints); ok && existing != nil {
		return existing
	}
	constraints := &dto.ChannelConstraints{}
	common.SetContextKey(c, constant.ContextKeyChannelConstraints, constraints)
	return constraints
}

func AppendTaskPluginIdentityFilter(c *gin.Context, pluginKey string) {
	if c == nil {
		return
	}
	channelTypes, pluginKeys := pinnedTaskPluginIdentities(c, pluginKey)
	filter := dto.ChannelFilter{
		Kind:                   dto.FilterTaskPluginIdentity,
		TaskPluginKey:          pluginKey,
		TaskPluginChannelTypes: channelTypes,
		TaskPluginKeys:         pluginKeys,
	}
	if c.Request != nil && c.Request.URL != nil {
		// An ordinary request may run on a plugin channel whose relay routes serve its path.
		filter.RequestPath = common.NormalizeRelayPath(c.Request.URL.Path)
	}
	GetChannelConstraints(c).AddFilter(filter)
}

type RetryParam struct {
	Ctx          *gin.Context
	TokenGroup   string
	ModelName    string
	RequestPath  string
	Retry        *int
	resetNextTry bool
}

func (p *RetryParam) GetRetry() int {
	if p.Retry == nil {
		return 0
	}
	return *p.Retry
}

func (p *RetryParam) SetRetry(retry int) {
	p.Retry = &retry
}

func (p *RetryParam) IncreaseRetry() {
	if p.resetNextTry {
		p.resetNextTry = false
		return
	}
	if p.Retry == nil {
		p.Retry = new(int)
	}
	*p.Retry++
}

func (p *RetryParam) ResetRetryNextTry() {
	p.resetNextTry = true
}

// CacheGetRandomSatisfiedChannel tries to get a random channel that satisfies the requirements.
// 尝试获取一个满足要求的随机渠道。
//
// For "auto" tokenGroup with cross-group Retry enabled:
// 对于启用了跨分组重试的 "auto" tokenGroup：
//
//   - Each group will exhaust all its priorities before moving to the next group.
//     每个分组会用完所有优先级后才会切换到下一个分组。
//
//   - Uses ContextKeyAutoGroupIndex to track current group index.
//     使用 ContextKeyAutoGroupIndex 跟踪当前分组索引。
//
//   - Uses ContextKeyAutoGroupRetryIndex to track the global Retry count when current group started.
//     使用 ContextKeyAutoGroupRetryIndex 跟踪当前分组开始时的全局重试次数。
//
//   - priorityRetry = Retry - startRetryIndex, represents the priority level within current group.
//     priorityRetry = Retry - startRetryIndex，表示当前分组内的优先级级别。
//
//   - When GetRandomSatisfiedChannel returns nil (priorities exhausted), moves to next group.
//     当 GetRandomSatisfiedChannel 返回 nil（优先级用完）时，切换到下一个分组。
//
// Example flow (2 groups, each with 2 priorities, RetryTimes=3):
// 示例流程（2个分组，每个有2个优先级，RetryTimes=3）：
//
//	Retry=0: GroupA, priority0 (startRetryIndex=0, priorityRetry=0)
//	         分组A, 优先级0
//
//	Retry=1: GroupA, priority1 (startRetryIndex=0, priorityRetry=1)
//	         分组A, 优先级1
//
//	Retry=2: GroupA exhausted → GroupB, priority0 (startRetryIndex=2, priorityRetry=0)
//	         分组A用完 → 分组B, 优先级0
//
//	Retry=3: GroupB, priority1 (startRetryIndex=2, priorityRetry=1)
//	         分组B, 优先级1
const maxAutoTotalAttempts = 6

func resolveOrderedRequestAutoGroups(c *gin.Context, userGroup, modelName string) []string {
	if c != nil {
		if cached, ok := common.GetContextKeyType[[]string](c, constant.ContextKeyAutoOrderedGroups); ok && len(cached) > 0 {
			return cached
		}
	}
	groups := GetRequestAutoGroups(c, userGroup)
	if len(groups) == 0 {
		return nil
	}
	ordered := OrderAutoGroupsByHealth(groups, modelName)
	if c != nil {
		common.SetContextKey(c, constant.ContextKeyAutoOrderedGroups, ordered)
	}
	return ordered
}

func usedChannelIDsFromContext(c *gin.Context) []int {
	if c == nil {
		return nil
	}
	raw := c.GetStringSlice("use_channel")
	if len(raw) == 0 {
		return nil
	}
	ids := make([]int, 0, len(raw))
	for _, item := range raw {
		if id, err := strconv.Atoi(item); err == nil && id > 0 {
			ids = append(ids, id)
		}
	}
	return ids
}

func CacheGetRandomSatisfiedChannel(param *RetryParam) (*model.Channel, string, error) {
	filters := GetChannelConstraints(param.Ctx).Filters
	affinityRetryOffset := param.Ctx.GetInt(ginKeyChannelAffinityRetryOffset)

	if param.TokenGroup == "auto" {
		if param.Ctx != nil && param.Ctx.Request != nil && param.Ctx.Request.Context().Err() != nil {
			return nil, param.TokenGroup, param.Ctx.Request.Context().Err()
		}
		userGroup := common.GetContextKeyString(param.Ctx, constant.ContextKeyUserGroup)
		autoGroups := resolveOrderedRequestAutoGroups(param.Ctx, userGroup, param.ModelName)
		if len(autoGroups) == 0 {
			return nil, param.TokenGroup, errors.New("auto groups is not enabled")
		}

		// startGroupIndex: the group index to start searching from
		// startGroupIndex: 开始搜索的分组索引
		startGroupIndex := 0
		hasSavedGroupIndex := false
		crossGroupRetry := common.GetContextKeyBool(param.Ctx, constant.ContextKeyTokenCrossGroupRetry)

		if lastGroupIndex, exists := common.GetContextKey(param.Ctx, constant.ContextKeyAutoGroupIndex); exists {
			if idx, ok := lastGroupIndex.(int); ok {
				startGroupIndex = idx
				hasSavedGroupIndex = true
			}
		}

		usedIDs := usedChannelIDsFromContext(param.Ctx)
		if crossGroupRetry && len(usedIDs) > 0 {
			if len(usedIDs) >= maxAutoTotalAttempts {
				return nil, param.TokenGroup, nil
			}
			const ginKeyAutoWrapped = "auto_group_wrapped"
			hasWrapped := param.Ctx != nil && param.Ctx.GetBool(ginKeyAutoWrapped)
			policy := RequestPolicy(param.Ctx)
			failedGroup := policy.SelectedGroup
			if failedGroup == "" {
				failedGroup = common.GetContextKeyString(param.Ctx, constant.ContextKeyAutoGroup)
			}
			if !hasSavedGroupIndex && failedGroup != "" {
				if idx := slices.Index(autoGroups, failedGroup); idx >= 0 {
					startGroupIndex = idx
				}
			}
			if startGroupIndex < 0 || startGroupIndex >= len(autoGroups) {
				hasWrapped = true
				if param.Ctx != nil {
					param.Ctx.Set(ginKeyAutoWrapped, true)
				}
				startGroupIndex = ((startGroupIndex % len(autoGroups)) + len(autoGroups)) % len(autoGroups)
			}

			if policy.LastAttemptForceGroupSwitch {
				policy.LastAttemptForceGroupSwitch = false
				if len(autoGroups) > 1 && autoGroups[startGroupIndex] == failedGroup {
					if startGroupIndex+1 >= len(autoGroups) {
						hasWrapped = true
						if param.Ctx != nil {
							param.Ctx.Set(ginKeyAutoWrapped, true)
						}
					}
					startGroupIndex = (startGroupIndex + 1) % len(autoGroups)
					common.SetContextKey(param.Ctx, constant.ContextKeyAutoGroupIndex, startGroupIndex)
					common.SetContextKey(param.Ctx, constant.ContextKeyAutoGroupRetryIndex, 0)
					param.SetRetry(0)
					affinityRetryOffset = 0
					if param.Ctx != nil {
						param.Ctx.Set(ginKeyChannelAffinityRetryOffset, 0)
					}
				}
			}

			perGroupMaxRetries := min(common.RetryTimes, 1)
			if len(autoGroups) == 1 {
				perGroupMaxRetries = min(common.RetryTimes, maxAutoTotalAttempts-1)
			}
			targetMinAttempts := min(common.RetryTimes+1, maxAutoTotalAttempts)
			totalAttemptsAfterThis := len(usedIDs) + 1

			untriedFilters := append(slices.Clone(filters), dto.ChannelFilter{
				Kind:               dto.FilterExcludeChannels,
				ExcludedChannelIDs: usedIDs,
			})

			// Phase 1: Search untried channels across all autoGroups (wrapping around so
			// other groups are tried first on severe failures while remaining channels in
			// earlier groups or failedGroup are still reachable if later groups lack the model).
			var lookupErr error
			for step := range len(autoGroups) {
				if startGroupIndex+step >= len(autoGroups) {
					hasWrapped = true
				}
				idx := (startGroupIndex + step) % len(autoGroups)
				autoGroup := autoGroups[idx]
				groupRetry := param.GetRetry()
				priorityRetry := max(groupRetry-affinityRetryOffset, 0)
				if step > 0 {
					groupRetry = 0
					priorityRetry = 0
				}
				logger.LogDebug(param.Ctx, "Auto selecting group: %s, priorityRetry: %d", autoGroup, priorityRetry)

				candidate, groupErr := model.GetRandomSatisfiedChannel(
					autoGroup,
					param.ModelName,
					priorityRetry,
					untriedFilters,
				)
				if groupErr != nil {
					lookupErr = groupErr
				}
				if groupErr != nil || candidate == nil {
					continue
				}

				common.SetContextKey(param.Ctx, constant.ContextKeyAutoGroup, autoGroup)
				logger.LogDebug(param.Ctx, "Auto selected group: %s", autoGroup)
				if step > 0 && param.Ctx != nil {
					param.Ctx.Set(ginKeyChannelAffinityRetryOffset, 0)
					if !hasWrapped {
						param.SetRetry(0)
					}
				}
				if hasWrapped && param.Ctx != nil {
					param.Ctx.Set(ginKeyAutoWrapped, true)
				}

				if totalAttemptsAfterThis >= maxAutoTotalAttempts {
					common.SetContextKey(param.Ctx, constant.ContextKeyAutoGroupIndex, len(autoGroups))
					param.SetRetry(common.RetryTimes)
					return candidate, autoGroup, nil
				}

				if !hasWrapped {
					if groupRetry >= perGroupMaxRetries {
						if idx+1 < len(autoGroups) {
							common.SetContextKey(param.Ctx, constant.ContextKeyAutoGroupIndex, idx+1)
							param.SetRetry(0)
							param.ResetRetryNextTry()
							if param.Ctx != nil {
								param.Ctx.Set(ginKeyChannelAffinityRetryOffset, 0)
							}
							return candidate, autoGroup, nil
						}
						if totalAttemptsAfterThis < targetMinAttempts {
							if param.Ctx != nil {
								param.Ctx.Set(ginKeyAutoWrapped, true)
								param.Ctx.Set(ginKeyChannelAffinityRetryOffset, 0)
							}
							common.SetContextKey(param.Ctx, constant.ContextKeyAutoGroupIndex, 0)
							param.SetRetry(totalAttemptsAfterThis - 1)
						} else {
							common.SetContextKey(param.Ctx, constant.ContextKeyAutoGroupIndex, len(autoGroups))
							param.SetRetry(common.RetryTimes)
						}
						return candidate, autoGroup, nil
					}
					// Check whether any untried channel still exists in [idx .. len(autoGroups)-1]
					// if we have already satisfied targetMinAttempts; if none exist, mark budget
					// exhausted on this attempt so DecideRelayRetry logs attempt_budget_exhausted.
					if totalAttemptsAfterThis >= targetMinAttempts {
						nextExcluded := append(slices.Clone(filters), dto.ChannelFilter{
							Kind:               dto.FilterExcludeChannels,
							ExcludedChannelIDs: append(slices.Clone(usedIDs), candidate.Id),
						})
						moreInForwardPass := false
						for remIdx := idx; remIdx < len(autoGroups); remIdx++ {
							if rem, remErr := model.GetRandomSatisfiedChannel(autoGroups[remIdx], param.ModelName, 0, nextExcluded); remErr == nil && rem != nil {
								moreInForwardPass = true
								break
							}
						}
						if !moreInForwardPass {
							common.SetContextKey(param.Ctx, constant.ContextKeyAutoGroupIndex, len(autoGroups))
							param.SetRetry(common.RetryTimes)
							return candidate, autoGroup, nil
						}
					}
					common.SetContextKey(param.Ctx, constant.ContextKeyAutoGroupIndex, idx)
					return candidate, autoGroup, nil
				}

				common.SetContextKey(param.Ctx, constant.ContextKeyAutoGroupIndex, (idx+1)%len(autoGroups))
				if totalAttemptsAfterThis >= targetMinAttempts {
					param.SetRetry(common.RetryTimes)
				} else {
					param.SetRetry(totalAttemptsAfterThis - 1)
				}
				return candidate, autoGroup, nil
			}

			// Phase 2: Every unique channel across autoGroups has been tried once, but
			// total attempts are still below `min(common.RetryTimes+1, maxAutoTotalAttempts)`
			// (for example, a single Sub2API pool channel `#6` serves `/v1/responses`).
			// Reuse eligible channels in round-robin order (avoiding immediate back-to-back
			// repeats when >=2 channels exist) so configured retries actually execute.
			if len(usedIDs) >= targetMinAttempts {
				return nil, param.TokenGroup, lookupErr
			}
			if param.Ctx != nil {
				param.Ctx.Set(ginKeyAutoWrapped, true)
				param.Ctx.Set(ginKeyChannelAffinityRetryOffset, 0)
			}
			lastUsedID := usedIDs[len(usedIDs)-1]
			avoidLastFilters := append(slices.Clone(filters), dto.ChannelFilter{
				Kind:               dto.FilterExcludeChannels,
				ExcludedChannelIDs: []int{lastUsedID},
			})
			for _, passFilters := range [][]dto.ChannelFilter{avoidLastFilters, filters} {
				for step := range len(autoGroups) {
					idx := (startGroupIndex + step) % len(autoGroups)
					autoGroup := autoGroups[idx]
					candidate, groupErr := model.GetRandomSatisfiedChannel(
						autoGroup,
						param.ModelName,
						0,
						passFilters,
					)
					if groupErr != nil {
						lookupErr = groupErr
						continue
					}
					if candidate == nil {
						continue
					}
					common.SetContextKey(param.Ctx, constant.ContextKeyAutoGroup, autoGroup)
					common.SetContextKey(param.Ctx, constant.ContextKeyAutoGroupIndex, (idx+1)%len(autoGroups))
					if totalAttemptsAfterThis >= targetMinAttempts {
						param.SetRetry(common.RetryTimes)
					} else {
						param.SetRetry(totalAttemptsAfterThis - 1)
					}
					return candidate, autoGroup, nil
				}
			}
			return nil, param.TokenGroup, lookupErr
		}

		// Initial attempt (len(usedIDs) == 0) or non-cross-group auto selection
		perGroupMaxRetries := min(common.RetryTimes, 1)
		if len(autoGroups) == 1 {
			perGroupMaxRetries = min(common.RetryTimes, maxAutoTotalAttempts-1)
		}
		var lookupErr error
		for i := startGroupIndex; i < len(autoGroups); i++ {
			autoGroup := autoGroups[i]
			groupRetry := param.GetRetry()
			if i > startGroupIndex {
				groupRetry = 0
			}
			priorityRetry := max(groupRetry-affinityRetryOffset, 0)
			logger.LogDebug(param.Ctx, "Auto selecting group: %s, priorityRetry: %d", autoGroup, priorityRetry)

			candidate, groupErr := model.GetRandomSatisfiedChannel(
				autoGroup,
				param.ModelName,
				priorityRetry,
				filters,
			)
			if groupErr != nil {
				lookupErr = groupErr
			}
			if groupErr != nil || candidate == nil {
				logger.LogDebug(param.Ctx, "No available channel in group %s for model %s at priorityRetry %d, trying next group", autoGroup, param.ModelName, priorityRetry)
				common.SetContextKey(param.Ctx, constant.ContextKeyAutoGroupIndex, i+1)
				common.SetContextKey(param.Ctx, constant.ContextKeyAutoGroupRetryIndex, 0)
				param.SetRetry(0)
				affinityRetryOffset = 0
				if param.Ctx != nil {
					param.Ctx.Set(ginKeyChannelAffinityRetryOffset, 0)
				}
				continue
			}
			common.SetContextKey(param.Ctx, constant.ContextKeyAutoGroup, autoGroup)
			if crossGroupRetry && groupRetry >= perGroupMaxRetries && i+1 < len(autoGroups) {
				common.SetContextKey(param.Ctx, constant.ContextKeyAutoGroupIndex, i+1)
				param.SetRetry(0)
				param.ResetRetryNextTry()
				if param.Ctx != nil {
					param.Ctx.Set(ginKeyChannelAffinityRetryOffset, 0)
				}
			} else {
				common.SetContextKey(param.Ctx, constant.ContextKeyAutoGroupIndex, i)
			}
			logger.LogDebug(param.Ctx, "Auto selected group: %s", autoGroup)
			return candidate, autoGroup, nil
		}
		return nil, param.TokenGroup, lookupErr
	}

	channel, err := model.GetRandomSatisfiedChannel(
		param.TokenGroup,
		param.ModelName,
		max(param.GetRetry()-affinityRetryOffset, 0),
		filters,
	)
	if err != nil {
		return nil, param.TokenGroup, err
	}
	return channel, param.TokenGroup, nil
}

func pinnedTaskPluginIdentities(c *gin.Context, expected string) ([]int, []string) {
	if c == nil || expected == "" {
		return nil, nil
	}
	// A shared host endpoint and a native route several plugins declare both
	// admit a channel of any candidate.
	var generation *jsplugin.RoutingGeneration
	var candidates []*jsplugin.LoadedPlugin
	if value, exists := c.Get(jsplugin.ContextKeyPinnedEndpoint); exists {
		if pinned, ok := value.(jsplugin.PinnedEndpoint); ok && len(pinned.Candidates) > 1 {
			generation = pinned.Generation
			for _, candidate := range pinned.Candidates {
				candidates = append(candidates, candidate.Plugin)
			}
		}
	} else if value, exists := c.Get(jsplugin.ContextKeyPinnedRoute); exists {
		if pinned, ok := value.(jsplugin.PinnedRoute); ok && len(pinned.Candidates) > 1 {
			generation = pinned.Generation
			for _, candidate := range pinned.Candidates {
				candidates = append(candidates, candidate.Plugin)
			}
		}
	}
	if generation != nil {
		expectedFound := false
		channelTypes := make([]int, 0, len(candidates))
		pluginKeys := make([]string, 0, len(candidates))
		seen := make(map[int]struct{}, len(candidates))
		for _, candidate := range candidates {
			if candidate == nil {
				continue
			}
			if candidate.Meta.Key == expected {
				expectedFound = true
			}
			pluginKeys = append(pluginKeys, candidate.Meta.Key)
			for _, channelType := range candidate.Meta.ChannelTypes {
				if _, duplicate := seen[channelType]; duplicate {
					continue
				}
				seen[channelType] = struct{}{}
				channelTypes = append(channelTypes, channelType)
			}
		}
		if expectedFound {
			return channelTypes, pluginKeys
		}
	}
	value, exists := c.Get(jsplugin.ContextKeyPinnedPlugin)
	pinned, ok := value.(jsplugin.PinnedPlugin)
	if !exists || !ok || pinned.Generation == nil || pinned.Plugin == nil || pinned.Plugin.Meta.Key != expected {
		return nil, nil
	}
	channelTypes := make([]int, 0, len(pinned.Plugin.Meta.ChannelTypes))
	for _, channelType := range pinned.Plugin.Meta.ChannelTypes {
		if channelType == 0 || channelType == constant.ChannelTypeTaskPlugin {
			continue
		}
		channelTypes = append(channelTypes, channelType)
	}
	return channelTypes, []string{expected}
}

// ChannelSelectError explains why SelectChannelForRequest found no channel.
// Callers render it for their transport: the HTTP distributor localizes
// MessageID with its own helpers and the Responses WebSocket relay wraps it in
// a NewAPIError. Message is set instead of MessageID when the text is a fixed
// error code that clients match on.
type ChannelSelectError struct {
	StatusCode int
	Code       types.ErrorCode
	MessageID  string
	Params     map[string]any
	Message    string
	// FilterKind and Channel identify a candidate rejected by request filters.
	FilterKind dto.ChannelFilterKind
	Channel    *model.Channel
	// NoAvailableChannel lets the distributor log any plugins claiming the model.
	NoAvailableChannel bool
}

// SelectChannelForRequest resolves the channel for one attempt with the rules
// shared by the HTTP distributor and the Responses WebSocket relay: a pinned
// channel wins, then session affinity (first attempt only), then a random
// eligible channel; every candidate must satisfy the request's channel
// filters. The group the channel was chosen from is returned for auto-group
// callers. The caller still applies SetupContextForSelectedChannel.
func SelectChannelForRequest(c *gin.Context, modelName string, retry *RetryParam) (*model.Channel, string, *ChannelSelectError) {
	constraints := GetChannelConstraints(c)
	if pin, found, overridden := constraints.ResolvedPin(); found {
		for _, lost := range overridden {
			logger.LogWarn(c, common.LogText(
				"channel pin overridden: winning_source=%s winning_channel_id=%d overridden_source=%s overridden_channel_id=%d",
				pin.Source, pin.ChannelId, lost.Source, lost.ChannelId,
			))
		}
		channel, err := model.CacheGetChannel(pin.ChannelId)
		if err != nil {
			return nil, "", pinnedChannelUnavailable(pin, http.StatusBadRequest, i18n.MsgDistributorInvalidChannelId)
		}
		if channel.Status != common.ChannelStatusEnabled {
			return nil, "", pinnedChannelUnavailable(pin, http.StatusForbidden, i18n.MsgDistributorChannelDisabled)
		}
		if ok, kind := model.ChannelSatisfiesFilters(channel, modelName, constraints.Filters); !ok {
			return nil, "", &ChannelSelectError{
				StatusCode: http.StatusBadRequest, Code: types.ErrorCode(kind), MessageID: i18n.MsgDistributorNoAvailableChannel,
				Params:     map[string]any{"Group": common.GetContextKeyString(c, constant.ContextKeyUsingGroup), "Model": modelName},
				FilterKind: kind, Channel: channel,
			}
		}
		if retry.TokenGroup == "auto" {
			if maxRatio, enabled := GetTokenRatioLimitFromContext(c); enabled {
				userGroup := common.GetContextKeyString(c, constant.ContextKeyUserGroup)
				actualRatio := GetUserGroupRatio(userGroup, "auto")
				if GroupRatioExceedsLimit(actualRatio, maxRatio) {
					return nil, "", &ChannelSelectError{
						StatusCode: http.StatusForbidden,
						Code:       types.ErrorCodeAccessDenied,
						MessageID:  i18n.MsgAuthTokenGroupRatioExceeded,
						Params: map[string]any{
							"Group":    "auto",
							"Ratio":    FormatGroupRatio(actualRatio),
							"MaxRatio": FormatGroupRatio(maxRatio),
						},
					}
				}
			}
		}
		return channel, "", nil
	}

	usingGroup := retry.TokenGroup
	var channel *model.Channel
	var selectGroup string
	if retry.GetRetry() == 0 && len(usedChannelIDsFromContext(c)) == 0 {
		if preferredChannelID, found := GetPreferredChannelByAffinity(c, modelName, usingGroup); found {
			affinityUsable := false
			preferred, err := model.CacheGetChannel(preferredChannelID)
			affinitySatisfied := false
			if err == nil && preferred != nil && preferred.Status == common.ChannelStatusEnabled {
				affinitySatisfied, _ = model.ChannelSatisfiesFilters(preferred, modelName, constraints.Filters)
			}
			if affinitySatisfied {
				if usingGroup == "auto" {
					userGroup := common.GetContextKeyString(c, constant.ContextKeyUserGroup)
					for _, g := range resolveOrderedRequestAutoGroups(c, userGroup, modelName) {
						if model.IsChannelEnabledForGroupModel(g, modelName, preferred.Id) {
							selectGroup = g
							common.SetContextKey(c, constant.ContextKeyAutoGroup, g)
							channel = preferred
							affinityUsable = true
							MarkChannelAffinityUsed(c, g, preferred.Id)
							break
						}
					}
				} else if model.IsChannelEnabledForGroupModel(usingGroup, modelName, preferred.Id) {
					channel = preferred
					selectGroup = usingGroup
					affinityUsable = true
					MarkChannelAffinityUsed(c, usingGroup, preferred.Id)
				}
			}
			if !affinityUsable && !ShouldKeepChannelAffinityOnChannelDisabled() {
				ClearCurrentChannelAffinityCache(c)
			}
			if !affinityUsable && RequestPolicy(c).SessionMode == "strict" {
				return nil, "", &ChannelSelectError{StatusCode: http.StatusServiceUnavailable, Message: "strict_session_binding_unavailable"}
			}
		}
	}

	if channel == nil {
		if usingGroup == "auto" {
			userGroup := common.GetContextKeyString(c, constant.ContextKeyUserGroup)
			if maxRatio, enabled := GetTokenRatioLimitFromContext(c); enabled &&
				len(GetRequestAutoGroups(c, userGroup)) == 0 &&
				HasUnfilteredRequestAutoGroups(c, userGroup) {
				return nil, "", &ChannelSelectError{
					StatusCode: http.StatusForbidden,
					Code:       types.ErrorCodeAccessDenied,
					MessageID:  i18n.MsgAuthTokenAutoGroupRatioExceeded,
					Params:     map[string]any{"MaxRatio": FormatGroupRatio(maxRatio)},
				}
			}
		}
		var err error
		var configured bool
		channel, selectGroup, err = CacheGetRandomSatisfiedChannel(retry)
		if channel == nil && err == nil {
			groups := []string{usingGroup}
			if usingGroup == "auto" {
				groups = GetRequestAutoGroups(c, common.GetContextKeyString(c, constant.ContextKeyUserGroup))
			}
			configured, err = model.IsModelConfiguredForGroups(groups, modelName)
		}
		if err != nil {
			showGroup := usingGroup
			if usingGroup == "auto" {
				showGroup = fmt.Sprintf("auto(%s)", selectGroup)
			}
			return nil, selectGroup, &ChannelSelectError{
				StatusCode: http.StatusServiceUnavailable, Code: types.ErrorCodeModelNotFound, MessageID: i18n.MsgDistributorGetChannelFailed,
				Params: map[string]any{"Group": showGroup, "Model": modelName, "Error": err.Error()},
			}
		}
		if channel == nil {
			status, messageID := http.StatusNotFound, i18n.MsgDistributorModelNotFound
			if configured {
				status, messageID = http.StatusServiceUnavailable, i18n.MsgDistributorNoAvailableChannel
			}
			return nil, selectGroup, &ChannelSelectError{
				StatusCode: status, Code: types.ErrorCodeModelNotFound, MessageID: messageID,
				Params: map[string]any{"Group": usingGroup, "Model": modelName}, NoAvailableChannel: true,
			}
		}
	}
	if ok, kind := model.ChannelSatisfiesFilters(channel, modelName, constraints.Filters); !ok {
		return nil, selectGroup, &ChannelSelectError{
			StatusCode: http.StatusServiceUnavailable, Code: types.ErrorCodeModelNotFound, MessageID: i18n.MsgDistributorNoAvailableChannel,
			Params:     map[string]any{"Group": common.GetContextKeyString(c, constant.ContextKeyUsingGroup), "Model": modelName},
			FilterKind: kind, Channel: channel, NoAvailableChannel: true,
		}
	}
	return channel, selectGroup, nil
}

// Origin-task pins report a fixed code so task polling can tell a retired
// channel from a malformed request.
func pinnedChannelUnavailable(pin dto.ChannelPin, statusCode int, messageID string) *ChannelSelectError {
	if pin.Source == dto.PinSourceOriginTask {
		return &ChannelSelectError{StatusCode: http.StatusBadRequest, Code: "origin_task_channel_disabled", Message: "origin_task_channel_disabled"}
	}
	return &ChannelSelectError{StatusCode: statusCode, MessageID: messageID}
}

// AppendUsedChannel records an attempted channel in the request's channel
// trail, which the retry log and the consume log's admin_info both read.
func AppendUsedChannel(c *gin.Context, channelID int) {
	c.Set("use_channel", append(c.GetStringSlice("use_channel"), fmt.Sprintf("%d", channelID)))
}
