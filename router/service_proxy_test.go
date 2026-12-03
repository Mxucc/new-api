package router

import (
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/gin-gonic/gin"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestBundledServicePathOwnership(t *testing.T) {
	for _, testCase := range []struct {
		name    string
		owned   bool
		matcher func(string) bool
		path    string
	}{
		{name: "invitations api root", owned: true, matcher: prefixMatcher(invitationsServicePaths), path: "/invitations/api"},
		{name: "invitations api path", owned: true, matcher: prefixMatcher(invitationsServicePaths), path: "/invitations/api/invitations/me"},
		{name: "invitations page stays on the dashboard", matcher: prefixMatcher(invitationsServicePaths), path: "/invitations"},
		{name: "invitations sibling path", matcher: prefixMatcher(invitationsServicePaths), path: "/invitations/apiary"},

		{name: "connect api root", owned: true, matcher: prefixMatcher(connectServicePaths), path: "/connect/api"},
		{name: "connect api clients", owned: true, matcher: prefixMatcher(connectServicePaths), path: "/connect/api/clients/abc"},
		{name: "connect authorize", owned: true, matcher: prefixMatcher(connectServicePaths), path: "/connect/authorize"},
		{name: "connect consent", owned: true, matcher: prefixMatcher(connectServicePaths), path: "/connect/authorize/consent"},
		{name: "connect token", owned: true, matcher: prefixMatcher(connectServicePaths), path: "/connect/token"},
		{name: "connect userinfo", owned: true, matcher: prefixMatcher(connectServicePaths), path: "/connect/userinfo"},
		{name: "connect discovery", owned: true, matcher: prefixMatcher(connectServicePaths), path: "/connect/.well-known/openid-configuration"},
		{name: "connect jwks", owned: true, matcher: prefixMatcher(connectServicePaths), path: "/connect/.well-known/jwks.json"},
		{name: "connect session exchange", owned: true, matcher: prefixMatcher(connectServicePaths), path: "/connect/auth/exchange"},
		{name: "connect app creation", owned: true, matcher: prefixMatcher(connectServicePaths), path: "/connect/clients"},
		{name: "connect page stays on the dashboard", matcher: prefixMatcher(connectServicePaths), path: "/connect"},
		{name: "connect authorizations page stays on the dashboard", matcher: prefixMatcher(connectServicePaths), path: "/connect/authorizations"},
		{name: "connect dashboard page stays on the dashboard", matcher: prefixMatcher(connectServicePaths), path: "/connect/dashboard"},
		{name: "connect console asset stays on the dashboard", matcher: prefixMatcher(connectServicePaths), path: "/connect/page.js"},
		{name: "connect sibling path", matcher: prefixMatcher(connectServicePaths), path: "/connections"},

		{name: "ai-bridge api root", owned: true, matcher: prefixMatcher(aiBridgeServicePaths), path: "/ai-bridge/api"},
		{name: "ai-bridge snapshot", owned: true, matcher: prefixMatcher(aiBridgeServicePaths), path: "/ai-bridge/api/snapshot"},
		{name: "ai-bridge session exchange", owned: true, matcher: prefixMatcher(aiBridgeServicePaths), path: "/ai-bridge/auth/exchange"},
		{name: "ai-bridge console stays on the dashboard", matcher: prefixMatcher(aiBridgeServicePaths), path: "/ai-bridge"},
		{name: "ai-bridge console asset stays on the dashboard", matcher: prefixMatcher(aiBridgeServicePaths), path: "/ai-bridge/admin.js"},
		{name: "ai-bridge sibling path", matcher: prefixMatcher(aiBridgeServicePaths), path: "/ai-bridge/apiary"},

		{name: "relay v1", owned: true, matcher: relayPathMatcher, path: "/v1/chat/completions"},
		{name: "relay v1beta", owned: true, matcher: relayPathMatcher, path: "/v1beta/models"},
		{name: "relay midjourney", owned: true, matcher: relayPathMatcher, path: "/mj/submit/imagine"},
		{name: "relay midjourney mode", owned: true, matcher: relayPathMatcher, path: "/turbo/mj/submit/imagine"},
		{name: "relay keeps dashboard api", matcher: relayPathMatcher, path: "/api/status"},
		{name: "relay v10 is not v1", matcher: relayPathMatcher, path: "/v10/chat/completions"},
	} {
		t.Run(testCase.name, func(t *testing.T) {
			assert.Equal(t, testCase.owned, testCase.matcher(testCase.path))
		})
	}
}

func newBundledServiceEngine() *gin.Engine {
	gin.SetMode(gin.TestMode)
	engine := gin.New()
	registerBundledServices(engine)
	// Stand-in for the embedded dashboard, which owns the remaining paths.
	engine.NoRoute(func(c *gin.Context) {
		c.String(http.StatusOK, "dashboard:"+c.Request.URL.Path)
	})
	return engine
}

func TestBundledServicesForwardRequests(t *testing.T) {
	received := make(chan string, 3)
	service := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		body, _ := io.ReadAll(request.Body)
		received <- request.Method + " " + request.URL.RequestURI() + " " + string(body)
		writer.Header().Set("Content-Type", "application/json")
		_, _ = writer.Write([]byte(`{"success":true}`))
	}))
	t.Cleanup(service.Close)

	t.Setenv(envInvitationsServiceURL, service.URL)
	t.Setenv(envConnectServiceURL, service.URL)
	t.Setenv(envAIBridgeServiceURL, "")

	engine := newBundledServiceEngine()
	gateway := httptest.NewServer(engine)
	t.Cleanup(gateway.Close)

	// invitations: the /invitations prefix is stripped because the service
	// serves its API under /api.
	response, err := http.Post(gateway.URL+"/invitations/api/invitations/withdraw?page=2", "application/json", strings.NewReader(`{"amount":1}`))
	require.NoError(t, err)
	defer response.Body.Close()
	body, err := io.ReadAll(response.Body)
	require.NoError(t, err)
	require.Equal(t, http.StatusOK, response.StatusCode)
	assert.JSONEq(t, `{"success":true}`, string(body))
	assert.Equal(t, "POST /api/invitations/withdraw?page=2 {\"amount\":1}", <-received)

	// connect: the path is forwarded unchanged.
	response, err = http.Get(gateway.URL + "/connect/api/clients")
	require.NoError(t, err)
	defer response.Body.Close()
	require.Equal(t, http.StatusOK, response.StatusCode)
	assert.Equal(t, "GET /connect/api/clients ", <-received)

	// The dashboard keeps the page paths of both services.
	for _, path := range []string{"/connect", "/connect/dashboard", "/ai-bridge"} {
		response, err = http.Get(gateway.URL + path)
		require.NoError(t, err)
		defer response.Body.Close()
		page, err := io.ReadAll(response.Body)
		require.NoError(t, err)
		assert.Equal(t, http.StatusOK, response.StatusCode)
		assert.Equal(t, "dashboard:"+path, string(page))
	}
}

func TestUnconfiguredServiceAnswersJSONNotFound(t *testing.T) {
	t.Setenv(envInvitationsServiceURL, "")
	t.Setenv(envConnectServiceURL, "")
	t.Setenv(envAIBridgeServiceURL, "")

	engine := newBundledServiceEngine()
	gateway := httptest.NewServer(engine)
	t.Cleanup(gateway.Close)

	for _, path := range []string{
		"/invitations/api/invitations/me",
		"/connect/api/clients",
		"/connect/authorize",
		"/ai-bridge/api/snapshot",
	} {
		response, err := http.Get(gateway.URL + path)
		require.NoError(t, err)
		defer response.Body.Close()
		body, err := io.ReadAll(response.Body)
		require.NoError(t, err)
		assert.Equal(t, http.StatusNotFound, response.StatusCode, path)
		assert.Contains(t, string(body), "service is not configured", path)
	}
}

func TestServiceWithInvalidURLIsTreatedAsAbsent(t *testing.T) {
	t.Setenv(envConnectServiceURL, "127.0.0.1:4000")

	engine := newBundledServiceEngine()
	gateway := httptest.NewServer(engine)
	t.Cleanup(gateway.Close)

	response, err := http.Get(gateway.URL + "/connect/api/clients")
	require.NoError(t, err)
	defer response.Body.Close()
	assert.Equal(t, http.StatusNotFound, response.StatusCode)
}

func TestConfiguredServiceReturnsBadGatewayWhenUnreachable(t *testing.T) {
	t.Setenv(envConnectServiceURL, "http://127.0.0.1:1")

	engine := newBundledServiceEngine()
	gateway := httptest.NewServer(engine)
	t.Cleanup(gateway.Close)

	response, err := http.Get(gateway.URL + "/connect/authorize")
	require.NoError(t, err)
	defer response.Body.Close()
	body, err := io.ReadAll(response.Body)
	require.NoError(t, err)
	assert.Equal(t, http.StatusBadGateway, response.StatusCode)
	assert.Equal(t, "connect service is unavailable", string(body))
}

func TestRelayRoutingRefusesToLoopBackIntoTheGateway(t *testing.T) {
	t.Setenv("PORT", "3000")
	t.Setenv(envAIBridgeRelayEnabled, "true")
	t.Setenv(envAIBridgeUpstreamBaseURL, "http://127.0.0.1:3000")
	t.Setenv(envAIBridgeServiceURL, "http://127.0.0.1:1")

	engine := newBundledServiceEngine()
	gateway := httptest.NewServer(engine)
	t.Cleanup(gateway.Close)

	// The relay rule is refused, so relay paths stay on the gateway.
	response, err := http.Post(gateway.URL+"/v1/chat/completions", "application/json", strings.NewReader("{}"))
	require.NoError(t, err)
	defer response.Body.Close()
	assert.Equal(t, http.StatusOK, response.StatusCode)

	body, err := io.ReadAll(response.Body)
	require.NoError(t, err)
	assert.Equal(t, "dashboard:/v1/chat/completions", string(body))
}

func TestRelayRoutingRequiresAConfiguredService(t *testing.T) {
	t.Setenv("PORT", "3000")
	t.Setenv(envAIBridgeRelayEnabled, "true")
	t.Setenv(envAIBridgeServiceURL, "")

	engine := newBundledServiceEngine()
	gateway := httptest.NewServer(engine)
	t.Cleanup(gateway.Close)

	// Without a service the relay switch cannot be honored, and relay paths must
	// keep working on the gateway instead of answering 404.
	response, err := http.Post(gateway.URL+"/v1/chat/completions", "application/json", strings.NewReader("{}"))
	require.NoError(t, err)
	defer response.Body.Close()
	body, err := io.ReadAll(response.Body)
	require.NoError(t, err)
	assert.Equal(t, http.StatusOK, response.StatusCode)
	assert.Equal(t, "dashboard:/v1/chat/completions", string(body))
}

func TestRelayRoutingForwardsWhenAIBridgeHasAnotherUpstream(t *testing.T) {
	service := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		writer.Header().Set("Content-Type", "application/json")
		_, _ = writer.Write([]byte(`{"upstream":"` + request.URL.Path + `"}`))
	}))
	t.Cleanup(service.Close)

	t.Setenv("PORT", "3000")
	t.Setenv(envAIBridgeRelayEnabled, "true")
	t.Setenv(envAIBridgeUpstreamBaseURL, "http://10.0.0.5:3000")
	t.Setenv(envAIBridgeServiceURL, service.URL)

	engine := newBundledServiceEngine()
	gateway := httptest.NewServer(engine)
	t.Cleanup(gateway.Close)

	for _, path := range []string{"/v1/chat/completions", "/turbo/mj/submit/imagine"} {
		response, err := http.Post(gateway.URL+path, "application/json", strings.NewReader("{}"))
		require.NoError(t, err)
		defer response.Body.Close()
		body, err := io.ReadAll(response.Body)
		require.NoError(t, err)
		require.Equal(t, http.StatusOK, response.StatusCode, path)
		assert.JSONEq(t, `{"upstream":"`+path+`"}`, string(body), path)
	}
}

func TestRelayProxyBridgesBriefLoopbackRestartWithout502(t *testing.T) {
	// Reserve an ephemeral loopback port, close it, then start listening 80ms
	// after the client sends a POST request with a JSON body.
	probeListener, err := net.Listen("tcp", "127.0.0.1:0")
	require.NoError(t, err)
	addr := probeListener.Addr().String()
	require.NoError(t, probeListener.Close())

	t.Setenv("PORT", "3000")
	t.Setenv(envAIBridgeRelayEnabled, "true")
	t.Setenv(envAIBridgeUpstreamBaseURL, "http://10.0.0.5:3000")
	t.Setenv(envAIBridgeServiceURL, "http://"+addr)

	engine := newBundledServiceEngine()
	gateway := httptest.NewServer(engine)
	t.Cleanup(gateway.Close)

	serverDone := make(chan struct{})
	go func() {
		defer close(serverDone)
		time.Sleep(80 * time.Millisecond)
		restartedListener, listenErr := net.Listen("tcp", addr)
		if listenErr != nil {
			return
		}
		srv := &http.Server{
			Handler: http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
				payload, _ := io.ReadAll(request.Body)
				writer.Header().Set("Content-Type", "application/json")
				_, _ = writer.Write(payload)
			}),
		}
		go func() {
			time.Sleep(500 * time.Millisecond)
			_ = srv.Close()
		}()
		_ = srv.Serve(restartedListener)
	}()

	response, err := http.Post(gateway.URL+"/v1/chat/completions", "application/json", strings.NewReader(`{"model":"gpt-4o"}`))
	require.NoError(t, err)
	defer response.Body.Close()
	body, err := io.ReadAll(response.Body)
	require.NoError(t, err)
	require.Equal(t, http.StatusOK, response.StatusCode)
	assert.JSONEq(t, `{"model":"gpt-4o"}`, string(body))
	<-serverDone
}

func TestEntrypointSupervisesRepeatedSelfRestartsAndUnhealthyProcess(t *testing.T) {
	entrypointPath, err := filepath.Abs("../docker/entrypoint.sh")
	require.NoError(t, err)
	require.FileExists(t, entrypointPath)

	tempDir := t.TempDir()
	binDir := filepath.Join(tempDir, "bin")
	dataDir := filepath.Join(tempDir, "data")
	require.NoError(t, os.MkdirAll(binDir, 0o755))
	require.NoError(t, os.MkdirAll(dataDir, 0o755))

	// Stand-in HTTP health responder controlled by atomic toggle to simulate
	// both healthy runs across >6 clean restarts and an unresponsive hang.
	var healthy atomic.Bool
	healthy.Store(true)
	healthSrv := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		if request.URL.Path == "/healthz" && healthy.Load() {
			writer.WriteHeader(http.StatusOK)
			_, _ = writer.Write([]byte(`{"status":"ok"}`))
			return
		}
		// Simulate connection refused / failure by hijacking and closing immediately.
		if hj, ok := writer.(http.Hijacker); ok {
			conn, _, hijackErr := hj.Hijack()
			if hijackErr == nil {
				_ = conn.Close()
				return
			}
		}
		writer.WriteHeader(http.StatusServiceUnavailable)
	}))
	t.Cleanup(healthSrv.Close)
	_, portStr, err := net.SplitHostPort(healthSrv.Listener.Addr().String())
	require.NoError(t, err)

	runsFile := filepath.Join(tempDir, "runs.log")
	hangFlag := filepath.Join(tempDir, "hang_mode")
	aiBridgeScript := fmt.Sprintf(`#!/bin/sh
echo run >> %q
count=$(wc -l < %q | tr -d ' ')
if [ -f %q ]; then
  trap 'exit 0' TERM INT
  while :; do sleep 1; done
fi
sleep 1
exit 0
`, runsFile, runsFile, hangFlag)
	require.NoError(t, os.WriteFile(filepath.Join(binDir, "ai-bridge"), []byte(aiBridgeScript), 0o755))

	gatewayReady := filepath.Join(tempDir, "gateway_done")
	gatewayScript := fmt.Sprintf(`#!/bin/sh
while [ ! -f %q ]; do
  sleep 1
done
exit 0
`, gatewayReady)
	gatewayBin := filepath.Join(binDir, "new-api")
	require.NoError(t, os.WriteFile(gatewayBin, []byte(gatewayScript), 0o755))

	cmd := exec.Command("/bin/sh", entrypointPath)
	cmd.Env = append(os.Environ(),
		"SERVICES_BIN_DIR="+binDir,
		"GATEWAY_BIN="+gatewayBin,
		"SERVICES_DATA_DIR="+dataDir,
		"AI_BRIDGE_LISTEN_ADDR=127.0.0.1:"+portStr,
		"INVITATIONS_AUTOSTART=false",
		"CONNECT_AUTOSTART=false",
		"SERVICES_READY_TIMEOUT_SECONDS=2",
		"SERVICES_HEALTHY_UPTIME_SECONDS=1",
		"SERVICES_HEALTHCHECK_INTERVAL_SECONDS=1",
		"SERVICES_HEALTHCHECK_FAILURES=2",
		"SESSION_SECRET=test-session-secret",
	)
	output, err := os.Create(filepath.Join(tempDir, "entrypoint.out"))
	require.NoError(t, err)
	defer output.Close()
	cmd.Stdout = output
	cmd.Stderr = output
	require.NoError(t, cmd.Start())
	t.Cleanup(func() {
		_ = os.WriteFile(gatewayReady, []byte("1"), 0o644)
		_ = cmd.Process.Kill()
		_ = cmd.Wait()
	})

	// 1. Verify ai-bridge survives > 6 clean self-restarts (previously died at 5).
	require.Eventually(t, func() bool {
		content, readErr := os.ReadFile(runsFile)
		if readErr != nil {
			return false
		}
		lines := strings.Split(strings.TrimSpace(string(content)), "\n")
		return len(lines) >= 7
	}, 15*time.Second, 200*time.Millisecond, "ai-bridge must keep restarting past 5 clean exits")

	// 2. Switch child into hang mode and fail /healthz; verify watchdog restarts it.
	require.NoError(t, os.WriteFile(hangFlag, []byte("1"), 0o644))
	var baselineRuns int
	require.Eventually(t, func() bool {
		content, readErr := os.ReadFile(runsFile)
		if readErr != nil {
			return false
		}
		baselineRuns = len(strings.Split(strings.TrimSpace(string(content)), "\n"))
		return baselineRuns >= 8
	}, 5*time.Second, 200*time.Millisecond)

	healthy.Store(false)
	require.Eventually(t, func() bool {
		content, readErr := os.ReadFile(runsFile)
		if readErr != nil {
			return false
		}
		currentRuns := len(strings.Split(strings.TrimSpace(string(content)), "\n"))
		return currentRuns > baselineRuns
	}, 10*time.Second, 200*time.Millisecond, "health watchdog must terminate and restart unresponsive ai-bridge")

	require.NoError(t, os.WriteFile(gatewayReady, []byte("1"), 0o644))
	require.NoError(t, cmd.Wait())
}
