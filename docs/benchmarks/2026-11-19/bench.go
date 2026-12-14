// Reproducible OpenAI-compatible mock and validating closed-loop load generator.
package main

import (
	"bufio"
	"bytes"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"net/http"
	"os"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

var mode = flag.String("mode", "load", "mock or load")
var url = flag.String("url", "http://127.0.0.1:19090/v1/chat/completions", "target")
var model = flag.String("model", "gpt-4o-mini", "model")
var scenario = flag.String("scenario", "instant", "instant, delay50, stream")
var concurrency = flag.Int("c", 1, "closed-loop concurrency")
var duration = flag.Duration("duration", 6*time.Second, "measurement window; drain included in elapsed")
var name = flag.String("name", "direct", "target name")
var rep = flag.Int("rep", 0, "repetition")
var requests atomic.Int64

const textContent = "benchmark-response:"

var answer = textContent + strings.Repeat("x", 1024-len(textContent))

func main() {
	flag.Parse()
	if *mode == "mock" {
		mock()
		return
	}
	load()
}
func mock() {
	http.HandleFunc("/health", func(w http.ResponseWriter, r *http.Request) { fmt.Fprint(w, "ok") })
	http.HandleFunc("/stats", func(w http.ResponseWriter, r *http.Request) { fmt.Fprintf(w, `{"requests":%d}`, requests.Load()) })
	http.HandleFunc("/v1/models", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		fmt.Fprint(w, `{"object":"list","data":[{"id":"gpt-4o-mini","object":"model","created":1,"owned_by":"openai"}]}`)
	})
	http.HandleFunc("/v1/chat/completions", func(w http.ResponseWriter, r *http.Request) {
		var p struct {
			Model    string `json:"model"`
			Stream   bool   `json:"stream"`
			Messages []struct {
				Content string `json:"content"`
			} `json:"messages"`
		}
		if r.Method != "POST" || json.NewDecoder(r.Body).Decode(&p) != nil {
			http.Error(w, "bad request", 400)
			return
		}
		requests.Add(1)
		delayed := len(p.Messages) > 0 && strings.HasPrefix(p.Messages[0].Content, "delay50:")
		if delayed || p.Stream {
			time.Sleep(50 * time.Millisecond)
		}
		if !p.Stream {
			w.Header().Set("Content-Type", "application/json")
			json.NewEncoder(w).Encode(map[string]any{"id": "chatcmpl-bench", "object": "chat.completion", "created": 1, "model": "gpt-4o-mini", "choices": []any{map[string]any{"index": 0, "message": map[string]any{"role": "assistant", "content": answer}, "finish_reason": "stop"}}, "usage": map[string]int{"prompt_tokens": 256, "completion_tokens": 256, "total_tokens": 512}})
			return
		}
		w.Header().Set("Content-Type", "text/event-stream")
		w.Header().Set("Cache-Control", "no-cache")
		for i := 0; i < 32; i++ {
			if i > 0 {
				time.Sleep(5 * time.Millisecond)
			}
			delta := map[string]string{"content": answer[i*32 : (i+1)*32]}
			if i == 0 {
				delta["role"] = "assistant"
			}
			chunk := map[string]any{"id": "chatcmpl-bench", "object": "chat.completion.chunk", "created": 1, "model": "gpt-4o-mini", "choices": []any{map[string]any{"index": 0, "delta": delta, "finish_reason": nil}}}
			b, _ := json.Marshal(chunk)
			fmt.Fprintf(w, "data: %s\n\n", b)
			w.(http.Flusher).Flush()
		}
		b, _ := json.Marshal(map[string]any{"id": "chatcmpl-bench", "object": "chat.completion.chunk", "created": 1, "model": "gpt-4o-mini", "choices": []any{map[string]any{"index": 0, "delta": map[string]string{}, "finish_reason": "stop"}}, "usage": map[string]int{"prompt_tokens": 256, "completion_tokens": 256, "total_tokens": 512}})
		fmt.Fprintf(w, "data: %s\n\ndata: [DONE]\n\n", b)
		w.(http.Flusher).Flush()
	})
	s := &http.Server{Addr: "0.0.0.0:19090", ReadHeaderTimeout: 10 * time.Second}
	panic(s.ListenAndServe())
}

type observation struct {
	ms, ttft float64
	first    bool
	off      float64
	status   int
	err      string
}

func percentile(v []float64, p float64) float64 {
	if len(v) == 0 {
		return 0
	}
	i := int(float64(len(v)-1) * p)
	return v[i]
}
func summary(v []float64) map[string]float64 {
	sort.Float64s(v)
	sum := 0.
	for _, x := range v {
		sum += x
	}
	avg := 0.
	if len(v) > 0 {
		avg = sum / float64(len(v))
	}
	return map[string]float64{"mean": avg, "p50": percentile(v, .5), "p95": percentile(v, .95), "p99": percentile(v, .99), "max": percentile(v, 1)}
}
func counter() int64 {
	c := http.Client{Timeout: 2 * time.Second}
	r, e := c.Get("http://127.0.0.1:19090/stats")
	if e != nil {
		return -1
	}
	defer r.Body.Close()
	var x struct {
		Requests int64 `json:"requests"`
	}
	json.NewDecoder(r.Body).Decode(&x)
	return x.Requests
}
func load() {
	transport := &http.Transport{MaxIdleConns: *concurrency + 16, MaxIdleConnsPerHost: *concurrency + 16, MaxConnsPerHost: *concurrency + 16, IdleConnTimeout: 90 * time.Second, DisableCompression: true}
	client := &http.Client{Transport: transport, Timeout: 15 * time.Second}
	prefix := *scenario + ":"
	payload, _ := json.Marshal(map[string]any{"model": *model, "messages": []any{map[string]string{"role": "user", "content": prefix + strings.Repeat("a", 1024-len(prefix))}}, "max_tokens": 256, "temperature": 0, "stream": *scenario == "stream"})
	obs := make(chan observation, 4096)
	var wg sync.WaitGroup
	start := time.Now()
	before := counter()
	deadline := time.Now().Add(*duration)
	for i := 0; i < *concurrency; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			firstReq := true
			for time.Now().Before(deadline) {
				t := time.Now()
				o := observation{first: firstReq, off: t.Sub(start).Seconds()}
				firstReq = false
				req, _ := http.NewRequest("POST", *url, bytes.NewReader(payload))
				req.Header.Set("Content-Type", "application/json")
				req.Header.Set("Authorization", "Bearer sk-bench-only")
				if *name == "portkey-configured" {
					req.Header.Set("x-portkey-provider", "openai")
					req.Header.Set("x-portkey-custom-host", "http://gwbench-mock:19090/v1")
				}
				r, e := client.Do(req)
				if e != nil {
					o.err = e.Error()
				} else {
					o.status = r.StatusCode
					if *scenario == "stream" && r.StatusCode == 200 {
						sc := bufio.NewScanner(r.Body)
						var content strings.Builder
						done := false
						first := true
						for sc.Scan() {
							line := sc.Text()
							if !strings.HasPrefix(line, "data:") {
								continue
							}
							v := strings.TrimSpace(strings.TrimPrefix(line, "data:"))
							if v == "[DONE]" {
								done = true
								continue
							}
							var x struct {
								Choices []struct {
									Delta struct {
										Content string `json:"content"`
									} `json:"delta"`
								} `json:"choices"`
							}
							if json.Unmarshal([]byte(v), &x) != nil {
								o.err = "invalid SSE JSON"
								continue
							}
							for _, ch := range x.Choices {
								if ch.Delta.Content != "" {
									if first {
										o.ttft = float64(time.Since(t).Microseconds()) / 1000
										first = false
									}
									content.WriteString(ch.Delta.Content)
								}
							}
						}
						if sc.Err() != nil {
							o.err = sc.Err().Error()
						}
						if content.String() != answer || !done {
							o.err = "invalid stream content or missing DONE"
						}
					} else {
						b, er := io.ReadAll(r.Body)
						if er != nil {
							o.err = er.Error()
						}
						if r.StatusCode == 200 {
							var x struct {
								Choices []struct {
									Message struct {
										Content string `json:"content"`
									} `json:"message"`
								} `json:"choices"`
							}
							if json.Unmarshal(b, &x) != nil || len(x.Choices) != 1 || x.Choices[0].Message.Content != answer {
								o.err = "invalid completion content"
							}
						} else {
							o.err = string(b)
							if len(o.err) > 300 {
								o.err = o.err[:300]
							}
						}
					}
					r.Body.Close()
				}
				o.ms = float64(time.Since(t).Microseconds()) / 1000
				obs <- o
			}
		}()
	}
	go func() { wg.Wait(); close(obs) }()
	var lat, ttft, all []float64
	var ttftFirst, ttftRest, ttftSteady []float64
	slowBySec := map[int]int{}
	errors := map[string]int{}
	statuses := map[int]int{}
	total := 0
	for o := range obs {
		total++
		all = append(all, o.ms)
		statuses[o.status]++
		if o.status == 200 && o.err == "" {
			lat = append(lat, o.ms)
			if o.ttft > 0 {
				ttft = append(ttft, o.ttft)
				if o.first {
					ttftFirst = append(ttftFirst, o.ttft)
				} else {
					ttftRest = append(ttftRest, o.ttft)
					if o.off >= 2 {
						ttftSteady = append(ttftSteady, o.ttft)
					}
				}
				if o.ttft > 100 {
					slowBySec[int(o.off)]++
				}
			}
		} else {
			key := fmt.Sprintf("%d %s", o.status, o.err)
			errors[key]++
		}
	}
	elapsed := time.Since(start).Seconds()
	after := counter()
	out := map[string]any{"name": *name, "scenario": *scenario, "concurrency": *concurrency, "repeat": *rep, "requested_seconds": duration.Seconds(), "elapsed_seconds": elapsed, "total": total, "success": len(lat), "success_rps": float64(len(lat)) / elapsed, "error_rate": float64(total-len(lat)) / float64(total), "latency_ms": summary(lat), "all_latency_ms": summary(all), "ttft_ms": summary(ttft), "ttft_first_ms": summary(ttftFirst), "ttft_rest_ms": summary(ttftRest), "ttft_steady_ms": summary(ttftSteady), "slow_ttft_by_start_sec": slowBySec, "statuses": statuses, "errors": errors, "upstream_requests": after - before, "time_utc": time.Now().UTC().Format(time.RFC3339), "payload_bytes": len(payload)}
	json.NewEncoder(os.Stdout).Encode(out)
}
