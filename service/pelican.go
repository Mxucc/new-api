package service

import (
	"encoding/json"
	"fmt"
	"strings"

	"github.com/QuantumNous/new-api/common"
	"github.com/QuantumNous/new-api/model"
)

// 鹈鹕测智（Pelican IQ test）用同一个提示词向模型要一段「SVG 鹈鹕骑自行车 2D 动画」，
// 再按交付结果打分。题目本身不提供任何与打分相关的线索，所以分数衡量的是模型把
// 一条多约束指令落成可渲染图形代码的能力，而不是某个基准测试的记忆答案。
// 题面与交付约定由后台配置提供（留空即用这里的默认值），所以默认值只在 model 里定义一份。
const PelicanPrompt = model.DefaultPelicanPrompt

// 交付约定单独追加，避免改动上面这条公共题面。
const PelicanPromptContract = model.DefaultPelicanContract

// 鹈鹕测智的判定档位。传输层失败用 failed，能拿到输出才进入三档评分。
const (
	PelicanVerdictHealthy  = "healthy"  // 满血：图形、主体、动画都到位
	PelicanVerdictDegraded = "degraded" // 降智：能画，但缺关键要素
	PelicanVerdictPoor     = "poor"     // 不达标：多数要素缺失
	PelicanVerdictFailed   = "failed"   // 调用或输出解析失败
	PelicanVerdictPending  = "pending"  // 还没有测过
)

// 各要素权重之和为 100，分数即模型智商（0-100）。
const (
	pelicanWeightDrawing   = 25 // 有没有 <svg> 图形
	pelicanWeightSubject   = 20 // 有没有鹈鹕
	pelicanWeightVehicle   = 20 // 有没有自行车
	pelicanWeightAnimation = 20 // 有没有动画
	pelicanWeightDelivery  = 15 // 交付体量是否像一段完整实现
)

var pelicanSubjectiveKeywords = []string{"pelican", "鹈鹕"}

var pelicanVehicleKeywords = []string{"bicycle", "bike", "自行车", "脚踏车"}

// 动画既可能来自 SMIL（<animate>），也可能来自 CSS 关键帧或 Web API。
var pelicanAnimationMarkers = []string{
	"<animate",
	"animatemotion",
	"animatetransform",
	"@keyframes",
	"requestanimationframe",
	"animation:",
	"animation-name",
	"transition:",
}

// PelicanScore 是鹈鹕测智的打分结果。
type PelicanScore struct {
	Score      int      `json:"score"`
	Verdict    string   `json:"verdict"`
	Dimensions []string `json:"dimensions"`
	HTML       string   `json:"-"`
}

func pelicanContainsAny(text string, markers []string) bool {
	for _, marker := range markers {
		if strings.Contains(text, marker) {
			return true
		}
	}
	return false
}

// ExtractPelicanHTML 从模型输出里取出 HTML/SVG 源码。
// 模型常把结果包在 ```html 围栏里，或在前后附带说明文字，这里都按「第一段可渲染代码」处理。
func ExtractPelicanHTML(output string) string {
	trimmed := strings.TrimSpace(output)
	if trimmed == "" {
		return ""
	}
	if start := strings.Index(trimmed, "```"); start >= 0 {
		rest := trimmed[start+3:]
		if newline := strings.IndexByte(rest, '\n'); newline >= 0 {
			rest = rest[newline+1:]
		}
		if end := strings.Index(rest, "```"); end >= 0 {
			rest = rest[:end]
		}
		if candidate := strings.TrimSpace(rest); candidate != "" {
			trimmed = candidate
		}
	}
	buf := []byte(trimmed)
	for i, ch := range buf {
		if ch >= 'A' && ch <= 'Z' {
			buf[i] = ch + ('a' - 'A')
		}
	}
	lower := string(buf)
	for _, opening := range []string{"<svg", "<!doctype", "<html", "<div"} {
		if index := strings.Index(lower, opening); index > 0 {
			trimmed = strings.TrimSpace(trimmed[index:])
			break
		}
	}
	return trimmed
}

// ScorePelicanOutput 按要素给模型输出打分，返回 0-100 的智商分与档位。
func ScorePelicanOutput(output string) PelicanScore {
	html := ExtractPelicanHTML(output)
	score := PelicanScore{HTML: html, Dimensions: []string{}}
	if html == "" {
		score.Verdict = PelicanVerdictFailed
		return score
	}
	lower := strings.ToLower(html)

	if strings.Contains(lower, "<svg") && strings.Contains(lower, "</svg>") {
		score.Score += pelicanWeightDrawing
		score.Dimensions = append(score.Dimensions, "drawing")
	}
	if pelicanContainsAny(lower, pelicanSubjectiveKeywords) {
		score.Score += pelicanWeightSubject
		score.Dimensions = append(score.Dimensions, "subject")
	}
	if pelicanContainsAny(lower, pelicanVehicleKeywords) {
		score.Score += pelicanWeightVehicle
		score.Dimensions = append(score.Dimensions, "vehicle")
	}
	if pelicanContainsAny(lower, pelicanAnimationMarkers) {
		score.Score += pelicanWeightAnimation
		score.Dimensions = append(score.Dimensions, "animation")
	}
	switch length := len(html); {
	case length >= 2000:
		score.Score += pelicanWeightDelivery
		score.Dimensions = append(score.Dimensions, "delivery")
	case length >= 600:
		score.Score += pelicanWeightDelivery / 2
		score.Dimensions = append(score.Dimensions, "delivery_partial")
	}

	switch {
	case score.Score >= 75:
		score.Verdict = PelicanVerdictHealthy
	case score.Score >= 45:
		score.Verdict = PelicanVerdictDegraded
	default:
		score.Verdict = PelicanVerdictPoor
	}
	return score
}

type pelicanContentBlock struct {
	Type string `json:"type"`
	Text string `json:"text"`
}

type pelicanResponsesItem struct {
	Type    string `json:"type"`
	Content any    `json:"content"`
}

type pelicanGeminiPart struct {
	Text    string `json:"text"`
	Thought bool   `json:"thought"`
}

type pelicanGeminiCandidate struct {
	Content struct {
		Parts []pelicanGeminiPart `json:"parts"`
	} `json:"content"`
}

type pelicanGeminiEnvelope struct {
	Candidates []pelicanGeminiCandidate `json:"candidates"`
	Error      json.RawMessage          `json:"error"`
}

type pelicanStreamChunk struct {
	Type    string `json:"type"`
	Message string `json:"message"`
	Text    string `json:"text"`
	Delta   any    `json:"delta"`
	Choices []struct {
		Delta struct {
			Content any `json:"content"`
		} `json:"delta"`
	} `json:"choices"`
	ContentBlock *pelicanContentBlock `json:"content_block"`
	Response     *struct {
		Output     []pelicanResponsesItem `json:"output"`
		OutputText string                 `json:"output_text"`
		Error      json.RawMessage        `json:"error"`
	} `json:"response"`
	Candidates []pelicanGeminiCandidate `json:"candidates"`
	Error      json.RawMessage          `json:"error"`
}

func (chunk pelicanStreamChunk) errorMessage(currentEvent string) string {
	if msg := pelicanErrorMessage(chunk.Error); msg != "" {
		return msg
	}
	if chunk.Response != nil {
		if msg := pelicanErrorMessage(chunk.Response.Error); msg != "" {
			return msg
		}
	}
	if (chunk.Type == "error" || currentEvent == "error") && strings.TrimSpace(chunk.Message) != "" {
		return strings.TrimSpace(chunk.Message)
	}
	return ""
}

func pelicanErrorMessage(raw json.RawMessage) string {
	trimmed := strings.TrimSpace(string(raw))
	if trimmed == "" || trimmed == "null" {
		return ""
	}
	var structured struct {
		Message string `json:"message"`
		Error   *struct {
			Message string `json:"message"`
		} `json:"error"`
	}
	if err := common.Unmarshal(raw, &structured); err == nil {
		if strings.TrimSpace(structured.Message) != "" {
			return strings.TrimSpace(structured.Message)
		}
		if structured.Error != nil && strings.TrimSpace(structured.Error.Message) != "" {
			return strings.TrimSpace(structured.Error.Message)
		}
	}
	var text string
	if err := common.Unmarshal(raw, &text); err == nil {
		return strings.TrimSpace(text)
	}
	return ""
}

func pelicanResponsesOutputText(items []pelicanResponsesItem, fallback string) string {
	var builder strings.Builder
	for _, item := range items {
		if item.Type != "" && item.Type != "message" {
			continue
		}
		text, err := pelicanContentText(item.Content)
		if err != nil {
			continue
		}
		builder.WriteString(text)
	}
	if builder.Len() > 0 {
		return builder.String()
	}
	return fallback
}

func pelicanGeminiPartsText(parts []pelicanGeminiPart) string {
	var builder strings.Builder
	for _, part := range parts {
		if part.Thought {
			continue
		}
		builder.WriteString(part.Text)
	}
	return builder.String()
}

// ChatCompletionOutput 取出探针响应里的助手文本，支持全部四种中转协议（JSON 与 SSE）：
// OpenAI Chat Completions、OpenAI Responses、Anthropic Messages 与 Gemini GenerateContent，
// 并把推理分块排除在外。
func ChatCompletionOutput(body []byte) (string, error) {
	trimmed := strings.TrimSpace(string(body))
	if trimmed == "" {
		return "", fmt.Errorf("pelican response is empty")
	}
	if strings.HasPrefix(trimmed, "data:") || strings.HasPrefix(trimmed, "event:") || strings.Contains(trimmed, "\ndata:") {
		return chatCompletionStreamOutput(trimmed)
	}
	if strings.HasPrefix(trimmed, "[") {
		var envelopes []pelicanGeminiEnvelope
		if err := common.Unmarshal(body, &envelopes); err != nil {
			return "", fmt.Errorf("parse pelican response: %w", err)
		}
		var builder strings.Builder
		seenCandidate := false
		for _, env := range envelopes {
			if msg := pelicanErrorMessage(env.Error); msg != "" {
				return "", fmt.Errorf("%s", msg)
			}
			if len(env.Candidates) > 0 {
				seenCandidate = true
				builder.WriteString(pelicanGeminiPartsText(env.Candidates[0].Content.Parts))
			}
		}
		if !seenCandidate {
			return "", fmt.Errorf("pelican response has no choices")
		}
		return builder.String(), nil
	}

	var payload struct {
		Object  string `json:"object"`
		Type    string `json:"type"`
		Message string `json:"message"`
		Choices []struct {
			Message struct {
				Content any `json:"content"`
			} `json:"message"`
		} `json:"choices"`
		Output     []pelicanResponsesItem   `json:"output"`
		OutputText string                   `json:"output_text"`
		Content    []pelicanContentBlock    `json:"content"`
		Candidates []pelicanGeminiCandidate `json:"candidates"`
		Error      json.RawMessage          `json:"error"`
	}
	if err := common.Unmarshal(body, &payload); err != nil {
		return "", fmt.Errorf("parse pelican response: %w", err)
	}
	if msg := pelicanErrorMessage(payload.Error); msg != "" {
		return "", fmt.Errorf("%s", msg)
	}
	if payload.Type == "error" && strings.TrimSpace(payload.Message) != "" {
		return "", fmt.Errorf("%s", strings.TrimSpace(payload.Message))
	}
	if len(payload.Choices) > 0 {
		return pelicanContentText(payload.Choices[0].Message.Content)
	}
	if len(payload.Output) > 0 || payload.Object == "response" || payload.OutputText != "" {
		return pelicanResponsesOutputText(payload.Output, payload.OutputText), nil
	}
	if len(payload.Content) > 0 || payload.Type == "message" {
		var builder strings.Builder
		for _, block := range payload.Content {
			if block.Type == "" || block.Type == "text" {
				builder.WriteString(block.Text)
			}
		}
		return builder.String(), nil
	}
	if len(payload.Candidates) > 0 {
		return pelicanGeminiPartsText(payload.Candidates[0].Content.Parts), nil
	}
	return "", fmt.Errorf("pelican response has no choices")
}

// chatCompletionStreamOutput 把 SSE 里所有正文增量拼成完整输出（兼容四种协议）。
func chatCompletionStreamOutput(body string) (string, error) {
	var builder strings.Builder
	var responsesFallback strings.Builder
	events := 0
	currentEvent := ""
	for line := range strings.SplitSeq(body, "\n") {
		trimmedLine := strings.TrimSpace(line)
		if trimmedLine == "" {
			currentEvent = ""
			continue
		}
		if eventName, ok := strings.CutPrefix(trimmedLine, "event:"); ok {
			currentEvent = strings.TrimSpace(eventName)
			continue
		}
		rawData, ok := strings.CutPrefix(trimmedLine, "data:")
		if !ok {
			continue
		}
		payload := strings.TrimSpace(rawData)
		if payload == "" || payload == "[DONE]" || !strings.HasPrefix(payload, "{") {
			continue
		}
		var chunk pelicanStreamChunk
		if err := common.UnmarshalJsonStr(payload, &chunk); err != nil {
			continue
		}
		if errMsg := chunk.errorMessage(currentEvent); errMsg != "" {
			return "", fmt.Errorf("%s", errMsg)
		}
		eventType := chunk.Type
		if eventType == "" {
			eventType = currentEvent
		}
		switch {
		case len(chunk.Choices) > 0:
			text, err := pelicanContentText(chunk.Choices[0].Delta.Content)
			if err != nil {
				continue
			}
			events++
			builder.WriteString(text)
		case eventType == "response.output_text.delta":
			if delta, ok := chunk.Delta.(string); ok {
				events++
				builder.WriteString(delta)
			}
		case eventType == "response.output_text.done":
			events++
			if chunk.Text != "" && responsesFallback.Len() == 0 {
				responsesFallback.WriteString(chunk.Text)
			}
		case eventType == "response.completed" || eventType == "response.incomplete":
			events++
			if chunk.Response != nil && responsesFallback.Len() == 0 {
				responsesFallback.WriteString(pelicanResponsesOutputText(chunk.Response.Output, chunk.Response.OutputText))
			}
		case strings.HasPrefix(eventType, "response."):
			events++
		case eventType == "content_block_start":
			events++
			if chunk.ContentBlock != nil && (chunk.ContentBlock.Type == "" || chunk.ContentBlock.Type == "text") {
				builder.WriteString(chunk.ContentBlock.Text)
			}
		case eventType == "content_block_delta":
			events++
			if deltaMap, ok := chunk.Delta.(map[string]any); ok {
				deltaType, _ := deltaMap["type"].(string)
				if deltaType == "" || deltaType == "text_delta" {
					if text, ok := deltaMap["text"].(string); ok {
						builder.WriteString(text)
					}
				}
			}
		case eventType == "message_start" || eventType == "message_delta" || eventType == "message_stop" || eventType == "content_block_stop":
			events++
		case len(chunk.Candidates) > 0:
			events++
			builder.WriteString(pelicanGeminiPartsText(chunk.Candidates[0].Content.Parts))
		}
	}
	if events == 0 {
		return "", fmt.Errorf("pelican stream has no content")
	}
	if builder.Len() == 0 && responsesFallback.Len() > 0 {
		return responsesFallback.String(), nil
	}
	return builder.String(), nil
}

// PelicanAnswerNote 说明这一条为什么没有可渲染的内容：把响应里的停止原因与输出用量报出来，
// 而不是只留一句「模型没返回内容」。
// 会推理的模型最常见的情况就是把预算全花在思考上（finish_reason=length），正文空着。
func PelicanAnswerNote(body []byte) string {
	text := string(body)
	note := "the answer carried no HTML"
	reason := pelicanLastField(text, "finish_reason")
	if reason == "" {
		reason = pelicanLastField(text, "stop_reason")
	}
	if reason == "" {
		reason = pelicanLastField(text, "finishReason")
	}
	if reason != "" {
		note += ", finish_reason=" + reason
	}
	tokens := pelicanLastField(text, "completion_tokens")
	if tokens == "" {
		tokens = pelicanLastField(text, "output_tokens")
	}
	if tokens == "" {
		tokens = pelicanLastField(text, "candidatesTokenCount")
	}
	if tokens != "" {
		note += ", completion_tokens=" + tokens
	}
	return note
}

// pelicanLastField 取 JSON（含 SSE 分块）里最后一次出现的字符串或数字字段值。
func pelicanLastField(text, field string) string {
	marker := `"` + field + `":`
	index := strings.LastIndex(text, marker)
	if index < 0 {
		return ""
	}
	rest := strings.TrimSpace(text[index+len(marker):])
	if quoted, ok := strings.CutPrefix(rest, `"`); ok {
		if end := strings.IndexByte(quoted, '"'); end >= 0 {
			return quoted[:end]
		}
		return ""
	}
	end := 0
	for end < len(rest) && rest[end] >= '0' && rest[end] <= '9' {
		end++
	}
	return rest[:end]
}

// pelicanContentText 把 content 字段还原成文本：字符串原样返回，分块数组只取正文块。
func pelicanContentText(content any) (string, error) {
	switch value := content.(type) {
	case string:
		return value, nil
	case []any:
		var builder strings.Builder
		for _, part := range value {
			chunk, ok := part.(map[string]any)
			if !ok {
				continue
			}
			if partType, hasType := chunk["type"].(string); hasType &&
				partType != "" &&
				partType != "text" &&
				partType != "output_text" {
				continue
			}
			if text, ok := chunk["text"].(string); ok {
				builder.WriteString(text)
			}
		}
		return builder.String(), nil
	case nil:
		return "", nil
	default:
		return "", fmt.Errorf("pelican response content is %T", content)
	}
}
