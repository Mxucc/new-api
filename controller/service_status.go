package controller

import (
	"net/http"
	"slices"
	"strconv"
	"time"

	"github.com/QuantumNous/new-api/common"
	"github.com/QuantumNous/new-api/constant"
	"github.com/QuantumNous/new-api/model"
	perfmetrics "github.com/QuantumNous/new-api/pkg/perf_metrics"
	"github.com/QuantumNous/new-api/service"
	"github.com/QuantumNous/new-api/setting/perf_metrics_setting"
	"github.com/gin-gonic/gin"
)

// serviceStatusWindows 是状态页支持的统计区间（小时）。
var serviceStatusWindows = []int{24, 72, 168}

// GetServiceStatus 返回被动式服务状态：只读真实请求的聚合结果，不发任何探测请求。
func GetServiceStatus(c *gin.Context) {
	c.Header("Cache-Control", "no-store")

	hours := 24
	if raw := c.Query("hours"); raw != "" {
		parsed, err := strconv.Atoi(raw)
		if err != nil {
			common.ApiErrorMsg(c, "invalid hours")
			return
		}
		hours = parsed
	}
	if !slices.Contains(serviceStatusWindows, hours) {
		common.ApiErrorMsg(c, "invalid hours")
		return
	}

	var groups []string
	if c.GetInt("role") < common.RoleAdminUser {
		userGroup := common.GetContextKeyString(c, constant.ContextKeyUserGroup)
		if userGroup == "" {
			userGroup = c.GetString("group")
		}
		if userGroup == "" {
			if userID := c.GetInt("id"); userID > 0 && (common.RedisEnabled || model.DB != nil) {
				if fetched, err := model.GetUserGroup(userID, false); err == nil {
					userGroup = fetched
				}
			}
		}
		usableGroups := service.GetUserUsableGroups(userGroup)
		groups = make([]string, 0, len(usableGroups)+1)
		hasAuto := false
		for group := range usableGroups {
			if group == "" {
				continue
			}
			if group == "auto" {
				hasAuto = true
			}
			groups = append(groups, group)
		}
		if !hasAuto {
			groups = append(groups, "auto")
		}
		slices.Sort(groups)
	}

	now := time.Now()
	bucketSeconds := perf_metrics_setting.GetBucketSeconds()
	queryStart, queryEnd, _, _ := service.ServiceStatusWindow(hours, bucketSeconds, now)
	buckets, err := perfmetrics.QuerySummaryBuckets(queryStart, queryEnd, groups)
	if err != nil {
		common.ApiError(c, err)
		return
	}

	samples := make([]service.ServiceStatusSample, 0, len(buckets))
	for _, bucket := range buckets {
		samples = append(samples, service.ServiceStatusSample{
			Group:     bucket.Group,
			Model:     bucket.ModelName,
			BucketTs:  bucket.BucketTs,
			Requests:  bucket.RequestCount,
			Successes: bucket.SuccessCount,
			LatencyMs: bucket.TotalLatencyMs,
		})
	}

	c.JSON(http.StatusOK, gin.H{
		"success": true,
		"data":    service.BuildServiceStatusForBucket(samples, hours, bucketSeconds, now),
	})
}
