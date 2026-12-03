package service

import (
	"math"
	"strings"

	"github.com/QuantumNous/new-api/common"
	"github.com/QuantumNous/new-api/constant"
	"github.com/QuantumNous/new-api/model"
	"github.com/QuantumNous/new-api/setting"
	"github.com/QuantumNous/new-api/setting/ratio_setting"
	"github.com/gin-gonic/gin"
	"github.com/shopspring/decimal"
)

const MaxTokenGroupRatioLimit = 1_000_000.0

func NormalizeTokenMaxGroupRatio(value float64) (float64, bool) {
	if math.IsNaN(value) || math.IsInf(value, 0) || value < 0 || value > MaxTokenGroupRatioLimit {
		return 0, false
	}
	return decimal.NewFromFloat(value).Round(6).InexactFloat64(), true
}

func GroupRatioExceedsLimit(groupRatio, maxRatio float64) bool {
	return decimal.NewFromFloat(groupRatio).Round(6).GreaterThan(decimal.NewFromFloat(maxRatio).Round(6))
}

func FormatGroupRatio(ratio float64) string {
	return decimal.NewFromFloat(ratio).Round(6).String()
}

func GetTokenRatioLimitFromContext(c *gin.Context) (float64, bool) {
	if c == nil || !common.GetContextKeyBool(c, constant.ContextKeyTokenRatioLimitEnabled) {
		return 0, false
	}
	maxRatio, ok := common.GetContextKeyType[float64](c, constant.ContextKeyTokenMaxGroupRatio)
	if !ok {
		return 0, true
	}
	return maxRatio, true
}

func TokenContextAllowsGroupRatio(c *gin.Context, userGroup, targetGroup string) (float64, float64, bool) {
	maxRatio, enabled := GetTokenRatioLimitFromContext(c)
	if !enabled || targetGroup == "" || targetGroup == "auto" {
		return 0, 0, true
	}
	actual := GetUserGroupRatio(userGroup, targetGroup)
	return actual, maxRatio, !GroupRatioExceedsLimit(actual, maxRatio)
}

func GetUserUsableGroups(userGroup string) map[string]string {
	groupsCopy := setting.GetUserUsableGroupsCopy()
	if userGroup != "" {
		specialSettings, b := ratio_setting.GetGroupRatioSetting().GroupSpecialUsableGroup.Get(userGroup)
		if b {
			// 处理特殊可用分组
			for specialGroup, desc := range specialSettings {
				if after, ok := strings.CutPrefix(specialGroup, "-:"); ok {
					// 移除分组
					groupToRemove := after
					delete(groupsCopy, groupToRemove)
				} else if after, ok := strings.CutPrefix(specialGroup, "+:"); ok {
					// 添加分组
					groupToAdd := after
					groupsCopy[groupToAdd] = desc
				} else {
					// 直接添加分组
					groupsCopy[specialGroup] = desc
				}
			}
		}
		// 如果userGroup不在UserUsableGroups中，返回UserUsableGroups + userGroup。
		// 描述是英文源文本，由 web 控制台翻译；管理员配置的描述原样显示。
		if _, ok := groupsCopy[userGroup]; !ok {
			groupsCopy[userGroup] = "User group"
		}
	}
	return groupsCopy
}

func GroupInUserUsableGroups(userGroup, groupName string) bool {
	_, ok := GetUserUsableGroups(userGroup)[groupName]
	return ok
}

func IsUserSelectableGroup(userGroup, groupName string) bool {
	if groupName == "" || groupName == "auto" {
		return false
	}
	return GroupInUserUsableGroups(userGroup, groupName) && ratio_setting.ContainsGroupRatio(groupName)
}

// GetUserAutoGroup 根据用户分组获取自动分组设置
func GetUserAutoGroup(userGroup string) []string {
	autoGroups := make([]string, 0)
	seen := make(map[string]struct{})
	for _, group := range setting.GetAutoGroups() {
		if !IsUserSelectableGroup(userGroup, group) {
			continue
		}
		if _, ok := seen[group]; ok {
			continue
		}
		seen[group] = struct{}{}
		autoGroups = append(autoGroups, group)
	}
	return autoGroups
}

// FilterUserTokenAutoGroups applies current permissions before the current
// per-token limit. It intentionally does not fall back to the global Auto list.
func FilterUserTokenAutoGroups(userGroup string, groups []string) []string {
	return filterUserTokenAutoGroups(userGroup, groups, false, 0)
}

func filterUserTokenAutoGroups(userGroup string, groups []string, ratioLimitEnabled bool, maxRatio float64) []string {
	maxCount := setting.GetMaxTokenAutoGroups()
	filtered := make([]string, 0, min(len(groups), maxCount))
	seen := make(map[string]struct{})
	for _, group := range groups {
		if !IsUserSelectableGroup(userGroup, group) {
			continue
		}
		if _, ok := seen[group]; ok {
			continue
		}
		if ratioLimitEnabled && GroupRatioExceedsLimit(GetUserGroupRatio(userGroup, group), maxRatio) {
			continue
		}
		seen[group] = struct{}{}
		filtered = append(filtered, group)
		if len(filtered) == maxCount {
			break
		}
	}
	return filtered
}

// HasUnfilteredRequestAutoGroups reports whether the token had at least one
// selectable Auto group before per-token multiplier filtering was applied.
func HasUnfilteredRequestAutoGroups(c *gin.Context, userGroup string) bool {
	if c == nil {
		return len(GetUserAutoGroup(userGroup)) > 0
	}
	value, ok := common.GetContextKey(c, constant.ContextKeyTokenAutoGroups)
	if !ok {
		return len(GetUserAutoGroup(userGroup)) > 0
	}
	groups, ok := value.([]string)
	if !ok {
		return false
	}
	return len(FilterUserTokenAutoGroups(userGroup, groups)) > 0
}

// GetRequestAutoGroups resolves the ordered Auto groups for the current token.
// The absence of the context value means that the token inherits the complete
// global Auto list; a present (even empty) value is an explicit token snapshot.
func GetRequestAutoGroups(c *gin.Context, userGroup string) []string {
	maxRatio, ratioLimitEnabled := GetTokenRatioLimitFromContext(c)
	value, ok := common.GetContextKey(c, constant.ContextKeyTokenAutoGroups)
	if !ok {
		base := GetUserAutoGroup(userGroup)
		if !ratioLimitEnabled {
			return base
		}
		filtered := make([]string, 0, len(base))
		for _, group := range base {
			if !GroupRatioExceedsLimit(GetUserGroupRatio(userGroup, group), maxRatio) {
				filtered = append(filtered, group)
			}
		}
		return filtered
	}
	groups, ok := value.([]string)
	if !ok {
		return []string{}
	}
	return filterUserTokenAutoGroups(userGroup, groups, ratioLimitEnabled, maxRatio)
}

// GetGroupsEnabledModels 按 groups 顺序获取各分组启用的模型并去重
func GetGroupsEnabledModels(groups []string) []string {
	seen := make(map[string]struct{})
	models := make([]string, 0)
	for _, group := range groups {
		for _, modelName := range model.GetGroupEnabledModels(group) {
			if _, ok := seen[modelName]; !ok {
				seen[modelName] = struct{}{}
				models = append(models, modelName)
			}
		}
	}
	return models
}

// GetUserGroupRatio 获取用户使用某个分组的倍率
// userGroup 用户分组
// group 需要获取倍率的分组
func GetUserGroupRatio(userGroup, group string) float64 {
	ratio, ok := ratio_setting.GetGroupGroupRatio(userGroup, group)
	if ok {
		return ratio
	}
	return ratio_setting.GetGroupRatio(group)
}
