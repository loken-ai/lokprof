//! Minimal API client for benchmarking. Speaks two protocols:
//!   * `Protocol::Ollama` - Ollama-native `/api/generate` NDJSON (Ollama, LOKEN).
//!   * `Protocol::OpenAI` - OpenAI-compatible `/v1/completions` SSE (vLLM).
//!
//! Only the types and methods needed for generate, load and unload.

use crate::quality::{TokenLogprob, TopLogprob};
use futures::StreamExt;
use reqwest::Client as HttpClient;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// Bytes of an answer kept for the coherence gate. Large enough for a whole bench answer, so a
/// streamed answer is judged on the same text as a non-streamed one.
const COHERENCE_TEXT_CAP: usize = 64 * 1024;

/// Bytes of a refused stream's body kept as the reason of the failure: an error message, not
/// a page.
const STATUS_BODY_BYTES: u64 = 2048;

/// Which wire protocol a target server speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// Ollama-native `/api/generate` (Ollama + LOKEN). Raw prompt, no chat
    /// template; server reports nanosecond prefill/decode durations.
    Ollama,
    /// OpenAI-compatible `/v1/completions` (vLLM). Raw prompt completion (no
    /// chat template - matches the Ollama raw path for apples-to-apples decode
    /// comparison). The model is fixed at server launch: there is no load /
    /// unload / pull lifecycle, and `num_ctx` is set via `--max-model-len` when
    /// the server starts, so per-request `num_ctx` is ignored. The OpenAI
    /// completions API reports no prefill/decode split, so decode rate is
    /// derived from wall-clock minus TTFT - use `--stream` for fair numbers.
    OpenAI,
}

/// What a cell measures - the workload, orthogonal to `Protocol` (the wire dialect). A text
/// completion and an image generation both go to an OpenAI-dialect server but are measured by
/// different clocks and judged by different gates, which is what this axis carries. The measuring
/// side is told the modality; it does not guess it from the model name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Modality {
    /// Prompt in, generated tokens out. The original path: tok/s, TTFT, ITL.
    Text,
    /// Text with an attached image (a caption or VQA). Same token metrics as `Text`.
    Vision,
    /// Prompt in, one image out (`/v1/images/generations`): latency and megapixels/s.
    ImageGen,
    /// Text in, audio out (`/v1/audio/speech`): latency and the real-time factor.
    Tts,
    /// Audio in, text out (`/v1/audio/transcriptions`): latency and word error rate.
    Asr,
    /// Prompt in, generated audio out (`/v1/audio/generations`): music or a sound effect.
    /// Same audio clock as TTS - latency and the real-time factor - but the reply is a JSON
    /// envelope with a base64 WAV, like image generation, not raw bytes.
    Music,
    /// Text in, one vector out (`/v1/embeddings`): latency, input tokens per second and the
    /// width of the vector.
    Embedding,
}

/// What one image-generation request measured: how long it took, the image it produced, and a
/// digest of the bytes so repeated runs can be checked for a deterministic pipeline the way the old
/// `image_parity` script did. The pixel count is the requested size - the throughput a server is
/// asked to deliver - not a re-decoded dimension, so it needs no image codec here.
#[derive(Debug, Clone)]
pub struct ImageMetrics {
    pub wall_clock_ms: f64,
    pub width: u32,
    pub height: u32,
    /// Millions of output pixels per second: the image analogue of decode tok/s.
    pub megapixels_per_s: f64,
    /// A digest of the decoded image bytes; equal across iterations means the pipeline is
    /// deterministic. Not cryptographic - it answers "did the output change", nothing more.
    pub digest: String,
    pub bytes: usize,
}

/// Turn an `/v1/images/generations` reply and the wall time it took into metrics. Separate from the
/// request so it is tested without a server. `size` is the requested `(width, height)`.
pub fn image_metrics_from(
    reply: &serde_json::Value,
    wall_clock_ms: f64,
    size: (u32, u32),
) -> Result<ImageMetrics, String> {
    use base64::Engine;
    let b64 = reply
        .get("data")
        .and_then(|d| d.get(0))
        .and_then(|e| e.get("b64_json"))
        .and_then(|s| s.as_str())
        .ok_or_else(|| {
            let s = reply.to_string();
            format!("no image in reply: {}", &s[..s.len().min(200)])
        })?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| format!("b64 decode: {e}"))?;
    let (width, height) = size;
    let px = width as f64 * height as f64;
    let megapixels_per_s = if wall_clock_ms > 0.0 {
        px / 1e6 / (wall_clock_ms / 1000.0)
    } else {
        0.0
    };
    let digest = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut h);
        format!("{:016x}", h.finish())
    };
    Ok(ImageMetrics {
        wall_clock_ms,
        width,
        height,
        megapixels_per_s,
        digest,
        bytes: bytes.len(),
    })
}

/// What one text-to-speech request measured: how long it took and how much audio it produced. The
/// headline number is the real-time factor - seconds of audio per second of wall time - which is to
/// TTS what decode tok/s is to text.
#[derive(Debug, Clone)]
pub struct AudioMetrics {
    pub wall_clock_ms: f64,
    pub audio_seconds: f64,
    /// Seconds of audio produced per second of wall time. Above 1.0 is faster than real time.
    pub real_time_factor: f64,
    pub bytes: usize,
}

/// Duration in seconds of a PCM WAV, read from its header - no audio codec needed. `None` if the
/// bytes are not a WAV or the header is malformed. Reads the byte rate from the `fmt ` chunk and
/// the `data` chunk size, walking the chunks so a `LIST`/`fact` before `data` does not fool it.
pub fn wav_duration_seconds(bytes: &[u8]) -> Option<f64> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let le32 = |i: usize| -> Option<u32> {
        bytes
            .get(i..i + 4)
            .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    };
    let mut byte_rate: Option<u32> = None;
    let mut data_size: Option<u32> = None;
    let mut off = 12usize;
    while off + 8 <= bytes.len() {
        let id = &bytes[off..off + 4];
        let sz = le32(off + 4)? as usize;
        let body = off + 8;
        if id == b"fmt " {
            byte_rate = le32(body + 8); // fmt: format(2) channels(2) rate(4) byte_rate(4)...
        } else if id == b"data" {
            data_size = Some(sz as u32);
            break;
        }
        off = body + sz + (sz & 1); // chunks are word-aligned
    }
    let br = byte_rate? as f64;
    let ds = data_size? as f64;
    if br <= 0.0 {
        return None;
    }
    Some(ds / br)
}

/// Turn a TTS audio reply and the wall time it took into metrics. Separate from the request so it is
/// tested without a server; expects a WAV (lokprof asks for `response_format: "wav"`).
pub fn tts_metrics_from(audio: &[u8], wall_clock_ms: f64) -> Result<AudioMetrics, String> {
    let audio_seconds = wav_duration_seconds(audio)
        .ok_or_else(|| format!("reply is not a parseable WAV ({} bytes)", audio.len()))?;
    let wall_s = wall_clock_ms / 1000.0;
    let real_time_factor = if wall_s > 0.0 {
        audio_seconds / wall_s
    } else {
        0.0
    };
    Ok(AudioMetrics {
        wall_clock_ms,
        audio_seconds,
        real_time_factor,
        bytes: audio.len(),
    })
}

/// What one embedding request measured: how long it took, the input tokens the server counted,
/// and the vector it returned. The vector is judged on its shape and its norm, which is what a
/// broken model gets wrong first: an empty, non-finite or all-zero vector.
#[derive(Debug, Clone)]
pub struct EmbedMetrics {
    pub wall_clock_ms: f64,
    /// Width of the returned vector.
    pub dims: usize,
    /// Input tokens the server reports, when it reports them.
    pub prompt_tokens: Option<u64>,
    /// Input tokens per second of wall time; `None` without a token count.
    pub tokens_per_s: Option<f64>,
    /// Euclidean norm of the vector.
    pub norm: f64,
}

/// Turn a `/v1/embeddings` reply and the wall time it took into metrics. Separate from the
/// request so it is tested without a server.
pub fn embed_metrics_from(
    reply: &serde_json::Value,
    wall_clock_ms: f64,
) -> Result<EmbedMetrics, String> {
    let vector = reply["data"][0]["embedding"]
        .as_array()
        .ok_or_else(|| "reply carries no data[0].embedding".to_string())?;
    if vector.is_empty() {
        return Err("the vector is empty".to_string());
    }
    let mut sum = 0.0f64;
    for v in vector {
        let x = v
            .as_f64()
            .ok_or_else(|| "the vector holds a non-number".to_string())?;
        if !x.is_finite() {
            return Err("the vector holds a non-finite value".to_string());
        }
        sum += x * x;
    }
    let norm = sum.sqrt();
    if norm == 0.0 {
        return Err("the vector is all zeros".to_string());
    }
    let prompt_tokens = reply["usage"]["prompt_tokens"].as_u64();
    let wall_s = wall_clock_ms / 1000.0;
    let tokens_per_s = prompt_tokens
        .filter(|_| wall_s > 0.0)
        .map(|t| t as f64 / wall_s);
    Ok(EmbedMetrics {
        wall_clock_ms,
        dims: vector.len(),
        prompt_tokens,
        tokens_per_s,
        norm,
    })
}

/// What one speech-recognition request measured: latency, the audio it was given, the real-time
/// factor, the transcript, and - when a reference was supplied - the word error rate.
#[derive(Debug, Clone)]
pub struct AsrMetrics {
    pub wall_clock_ms: f64,
    pub audio_seconds: f64,
    /// Seconds of audio transcribed per second of wall time. Above 1.0 is faster than real time.
    pub real_time_factor: f64,
    /// Word error rate against the reference, in `[0, 1+]`; `None` when no reference was given.
    pub wer: Option<f64>,
    pub transcript: String,
}

/// Word error rate of `hypothesis` against `reference`: the word-level edit distance over the
/// reference length. Both are lowercased and stripped of punctuation first, the usual WER
/// normalization, so casing and a trailing period do not count as errors.
pub fn word_error_rate(hypothesis: &str, reference: &str) -> f64 {
    fn words(s: &str) -> Vec<String> {
        s.to_lowercase()
            .split_whitespace()
            .map(|w| {
                w.chars()
                    .filter(|c| c.is_alphanumeric())
                    .collect::<String>()
            })
            .filter(|w| !w.is_empty())
            .collect()
    }
    let h = words(hypothesis);
    let r = words(reference);
    if r.is_empty() {
        return if h.is_empty() { 0.0 } else { 1.0 };
    }
    // Levenshtein over word sequences, two rolling rows.
    let mut prev: Vec<usize> = (0..=h.len()).collect();
    let mut cur = vec![0usize; h.len() + 1];
    for (i, rw) in r.iter().enumerate() {
        cur[0] = i + 1;
        for (j, hw) in h.iter().enumerate() {
            let cost = usize::from(rw != hw);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[h.len()] as f64 / r.len() as f64
}

/// Assemble ASR metrics from a transcript, the wall time, the input audio (for its duration), and an
/// optional reference transcript (for the word error rate). Separate from the request so it tests
/// without a server.
pub fn asr_metrics_from(
    transcript: String,
    wall_clock_ms: f64,
    input_audio: &[u8],
    reference: Option<&str>,
) -> AsrMetrics {
    let audio_seconds = wav_duration_seconds(input_audio).unwrap_or(0.0);
    let wall_s = wall_clock_ms / 1000.0;
    let real_time_factor = if wall_s > 0.0 {
        audio_seconds / wall_s
    } else {
        0.0
    };
    let wer = reference.map(|r| word_error_rate(&transcript, r));
    AsrMetrics {
        wall_clock_ms,
        audio_seconds,
        real_time_factor,
        wer,
        transcript,
    }
}

/// Ollama generate request (POST /api/generate)
#[derive(Debug, Clone, Serialize)]
pub struct GenerateRequest {
    pub model: String,
    pub prompt: String,
    #[serde(default)]
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_alive: Option<String>,
    /// Base64-encoded images for vision models. Ollama's /api/generate accepts
    /// `images[]` as plain base64 strings (no `data:` prefix); LOKEN matches
    /// that shape. None for text-only benches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<String>>,
    /// Disable thinking so reasoning models (gemma4, qwen3, deepcoder) emit their
    /// DIRECT answer into `response` instead of a separate thinking channel.
    /// Without it a reasoning model can return an empty `response` with its output routed
    /// to the thinking channel instead, which reads as a broken cell rather than a
    /// configuration one. `think` is ollama's field, `thinking` is LOKEN's; each engine
    /// ignores the other's, so both end up emitting content -> fair comparison.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub think: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<bool>,
    /// Send the prompt UNWRAPPED, which is what this bench has always said it does.
    ///
    /// `/api/generate` applies the model's chat template by default - ollama's contract,
    /// and LOKEN matches it - so without this those two answer a story opening presented
    /// as a user message while vLLM, benched on `/v1/completions`, continues it. Three
    /// engines, two different questions, on prompts written as continuations.
    ///
    /// It shows up as models that look like they stop early: qwen3-coder-next replied
    /// "It seems your message was cut off. Could you please complete the sentence?" and
    /// the cell recorded a token deficit against ollama's 128.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<bool>,
    /// Ask for the log-probability of each generated token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logprobs: Option<bool>,
    /// How many of the most likely tokens to return at each position.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_logprobs: Option<u8>,
}

/// Ollama generate response
#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct GenerateResponse {
    pub model: String,
    #[serde(default)]
    pub response: String,
    /// Reasoning models (e.g. qwen3 with thinking mode) emit content here
    /// instead of in `response`. We count it as a token for streaming metrics.
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub done_reason: Option<String>,
    /// Explicit error field (some servers use this); we also detect in-band
    /// errors that are stuffed into `response` below.
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub total_duration: Option<u64>,
    #[serde(default)]
    pub load_duration: Option<u64>,
    #[serde(default)]
    pub prompt_eval_count: Option<u64>,
    #[serde(default)]
    pub prompt_eval_duration: Option<u64>,
    #[serde(default)]
    pub eval_count: Option<u64>,
    #[serde(default)]
    pub eval_duration: Option<u64>,
    /// The tokens of this body with their log-probabilities, when the request asked for them.
    #[serde(default)]
    pub logprobs: Option<Vec<TokenLogprob>>,
}

/// The log-probabilities of a streamed line, read apart from its text.
#[derive(Debug, Clone, Deserialize)]
struct LogprobsLine {
    #[serde(default)]
    logprobs: Option<Vec<TokenLogprob>>,
}

/// The `logprobs` object of a `/v1/completions` choice: parallel arrays, 1 entry per token.
/// `top_logprobs` maps each likely token to its log-probability.
#[derive(Debug, Clone, Deserialize, Default)]
struct CompletionLogprobs {
    #[serde(default)]
    tokens: Vec<String>,
    #[serde(default)]
    token_logprobs: Vec<Option<f64>>,
    #[serde(default)]
    top_logprobs: Vec<Option<std::collections::BTreeMap<String, f64>>>,
}

impl CompletionLogprobs {
    /// The entries in the shape of OpenAI's `logprobs.content[]`.
    ///
    /// The alternatives are sorted from the most likely.
    /// The entries stop at the first token whose log-probability is `null`.
    fn entries(&self) -> Vec<TokenLogprob> {
        self.tokens
            .iter()
            .zip(&self.token_logprobs)
            .map_while(|(token, lp)| lp.map(|lp| (token, lp)))
            .enumerate()
            .map(|(i, (token, logprob))| {
                let mut top: Vec<TopLogprob> = self
                    .top_logprobs
                    .get(i)
                    .and_then(Option::as_ref)
                    .map(|m| {
                        m.iter()
                            .map(|(t, l)| TopLogprob {
                                token: t.clone(),
                                logprob: *l,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                top.sort_by(|a, b| b.logprob.total_cmp(&a.logprob));
                TokenLogprob {
                    token: token.clone(),
                    logprob,
                    top_logprobs: top,
                }
            })
            .collect()
    }
}

impl GenerateResponse {
    /// Detect server-side failures that arrive as HTTP 200 with an error
    /// description in the response body.
    ///
    /// LOKEN (and occasionally Ollama) pack generation failures into the
    /// `response` field with a `"Error generating response: ..."` prefix and
    /// set `done=true` without any timing fields. Earlier bench runs silently
    /// treated these as 0-token successes; catch them here so the bench fails
    /// the cell instead of logging a zero.
    pub fn as_server_error(&self) -> Option<String> {
        if let Some(err) = &self.error {
            if !err.is_empty() {
                return Some(err.clone());
            }
        }
        // Known LOKEN in-band error format.
        if self.response.starts_with("Error generating response:")
            || self.response.starts_with("Error: ")
        {
            return Some(self.response.clone());
        }
        None
    }
}

// OpenAI-compatible /v1/completions types (vLLM) ------------------------------

/// OpenAI text-completion request (POST /v1/completions). We use the raw
/// completions endpoint (not /v1/chat/completions) so no chat template is
/// applied - matching the Ollama `/api/generate` raw path for a fair decode
/// comparison on the continuation-style bench prompts.
#[derive(Debug, Clone, Serialize)]
struct OpenAiCompletionRequest {
    model: String,
    prompt: String,
    max_tokens: usize,
    stream: bool,
    /// Greedy decode for determinism across servers.
    temperature: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<serde_json::Value>,
    /// How many of the most likely tokens to return at each position.
    /// The field of this route carries the count and asks for the log-probabilities.
    #[serde(skip_serializing_if = "Option::is_none")]
    logprobs: Option<u8>,
}

/// Token accounting block returned by both stream and non-stream responses.
#[derive(Debug, Clone, Deserialize, Default)]
struct OpenAiUsage {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
}

/// Non-streaming /v1/completions response.
#[derive(Debug, Clone, Deserialize)]
struct OpenAiCompletionResponse {
    #[serde(default)]
    choices: Vec<OpenAiChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct OpenAiChoice {
    #[serde(default)]
    text: String,
    #[serde(default)]
    logprobs: Option<CompletionLogprobs>,
}

/// Streaming /v1/completions chunk (one per `data: {...}` SSE line). The final
/// chunk (when `stream_options.include_usage` is set) carries `usage` with an
/// empty `choices` array.
#[derive(Debug, Clone, Deserialize)]
struct OpenAiCompletionChunk {
    #[serde(default)]
    choices: Vec<OpenAiChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

/// What one streamed request yields to the caller: time to the first chunk, the server's
/// final NDJSON body if it sent one, how many chunks carried text, the per-token arrival
/// times, the accumulated text, and the wall clock. Named because a six-element tuple in the
/// most-scrutinised function in the file is not something a reader should have to decode.
/// The last element is the log-probabilities the lines carried, `None` when no line carried any.
type StreamOutcome = (
    Option<f64>,
    Option<String>,
    u64,
    Vec<f64>,
    String,
    f64,
    Option<Vec<TokenLogprob>>,
);

/// Metrics extracted from a single benchmark iteration
#[derive(Debug, Clone, Default)]
pub struct IterationMetrics {
    /// Wall-clock time for the entire request
    pub wall_clock_ms: f64,
    /// Model load time (ms), if reported
    pub load_time_ms: Option<f64>,
    /// Time to first token / prompt eval (ms)
    pub ttft_ms: Option<f64>,
    /// Prompt tokens processed
    pub prompt_tokens: Option<u64>,
    /// Prompt throughput (tok/s)
    pub prompt_tok_s: Option<f64>,
    /// Completion throughput (tok/s)
    pub completion_tok_s: Option<f64>,
    /// Decode time per generated token (ms), the inverse of `completion_tok_s`.
    ///
    /// It is that and nothing else. This field once documented itself as the
    /// server's eval_duration / eval_count and as length-invariant; it never
    /// held that, and a reader who believed the comment read a client-observed
    /// rate as a server-side one.
    pub decode_ms_per_token: Option<f64>,
    /// The same rate as the SERVER reports it: eval_count / eval_duration.
    ///
    /// `None` for engines that publish no prefill/decode split, vLLM among them,
    /// which is why the headline rate is the client-observed one - scoring two
    /// engines by their own bookkeeping and a third by the clock would compare
    /// the bookkeeping. This is recorded beside it so the two can be seen to
    /// disagree: at 2 ms a token the client's read loop costs as much as the
    /// token, and only having both makes that visible.
    pub server_decode_tok_s: Option<f64>,
    /// End-to-end latency (ms) from server
    pub e2e_latency_ms: f64,
    /// Tokens generated (server's eval_count - includes template/control tokens).
    pub tokens_generated: Option<u64>,
    /// Non-empty content chunks received via streaming. Differs from
    /// `tokens_generated` for chat-template-leaking models (gemma4/qwen3
    /// emit `<start_of_turn>`/`<end_of_turn>`/`model:` template tokens that
    /// have empty response content but count toward server's eval_count).
    /// When tokens_generated >> content_tokens, the model is wasting cycles
    /// on template tokens - bench tok/s based on tokens_generated is
    /// CORRECT (real decode work) but the user-visible output is short.
    pub content_tokens: Option<u64>,
    /// Inter-token latencies in ms (gap between consecutive non-empty chunks).
    /// Only populated for streaming requests. Empty for non-streaming.
    pub inter_token_latencies_ms: Vec<f64>,
    /// First ~120 chars of generated text. Shown after the cell completes, so a reader can
    /// see what was answered; never judged, because 120 characters of a 500-character answer
    /// is not the answer.
    pub response_preview: Option<String>,
    /// The whole answer, kept in memory to compare it with another engine's.
    /// A record holds it only when the run asked for log-probabilities.
    pub response_text: String,
    /// Each token of the answer with its log-probability.
    /// `None` when the run did not ask for them or the engine sent none.
    pub logprobs: Option<Vec<TokenLogprob>>,
    /// Whether the WHOLE answer was a repeating pattern rather than an answer.
    ///
    /// Decided here, where the text is still complete, and carried rather than recomputed.
    /// The gate used to run on `response_preview`: an answer that opened with a sentence and
    /// then looped to the end passed, because the loop began past the cut.
    pub degenerate: Option<bool>,
    /// Client wall-clock time (ms, from request start) of the first generated
    /// token. Marks the prefill->decode boundary so the energy sampler can
    /// isolate decode-phase energy (excluding prefill). Streaming only.
    pub first_token_wall_ms: Option<f64>,
}

/// How long the engine keeps the model loaded after a request.
pub const KEEP_ALIVE: &str = "30m";

/// HTTP client for benchmarking
pub struct BenchClient {
    base_url: String,
    http: HttpClient,
    verbose: bool,
    protocol: Protocol,
    /// When set, injects `num_gpu` into the Ollama `options` (0 = force CPU).
    /// Ollama-only: LOKEN and vLLM never see it. It exists for the CPU-vs-CPU cell, where
    /// the other engines are put on the CPU by how they were launched. Setting it without
    /// doing the same to them measures one engine on a CPU against another on a GPU.
    num_gpu: Option<usize>,
    /// How long a request is waited on.
    /// It is also how long a silent stream is waited on.
    timeout: Duration,
    /// How many of the most likely tokens to ask for at each position.
    /// `None` asks for no log-probability.
    top_logprobs: Option<u8>,
}

/// The digest of the model file `model` that a `/api/tags` body lists, matched on `name` or
/// `model`. `None` when the body is not JSON, the model is not listed or it carries no digest.
pub fn model_digest_from(tags_body: &str, model: &str) -> Option<String> {
    let body: serde_json::Value = serde_json::from_str(tags_body).ok()?;
    body.get("models")?
        .as_array()?
        .iter()
        .find(|m| {
            ["name", "model"]
                .iter()
                .any(|k| m.get(k).and_then(|v| v.as_str()) == Some(model))
        })?
        .get("digest")?
        .as_str()
        .map(String::from)
}

/// How one request of a pull ended.
enum PullEnd {
    /// The server said `success`.
    Success,
    /// The server refused the pull or said it failed.
    Failed(String),
    /// The stream stopped before the server said how the pull ended.
    Cut(String),
}

/// What the frames of a pull have shown so far.
#[derive(Clone, Default)]
struct PullProgress {
    /// The status printed last.
    status: String,
    /// Whether the next frame starts a new line, after a cut.
    fresh: bool,
    /// How many statuses have been printed.
    statuses: usize,
    /// The most bytes a frame has said are done.
    completed: u64,
}

impl PullProgress {
    /// Print what the frame `obj` says.
    /// Returns how the pull ended when the frame says it.
    fn take(&mut self, obj: &serde_json::Value) -> Option<PullEnd> {
        if let Some(e) = obj.get("error").and_then(|e| e.as_str()) {
            return Some(PullEnd::Failed(format!("Pull failed: {}", e)));
        }
        let status = obj.get("status").and_then(|s| s.as_str()).unwrap_or("");
        if status == "success" {
            return Some(PullEnd::Success);
        }
        if status != self.status || self.fresh {
            if !self.status.is_empty() && !self.fresh {
                println!();
            }
            print!("    {}", status);
            if status != self.status {
                self.statuses += 1;
            }
            self.status = status.to_string();
            self.fresh = false;
        }
        if let (Some(completed), Some(total)) = (
            obj.get("completed").and_then(serde_json::Value::as_u64),
            obj.get("total").and_then(serde_json::Value::as_u64),
        ) {
            self.completed = self.completed.max(completed);
            if total > 0 {
                let pct = (completed as f64 / total as f64) * 100.0;
                print!(" {:.0}%", pct);
            }
        }
        None
    }

    /// Whether a status or a byte has come since `before`.
    fn advanced_from(&self, before: &PullProgress) -> bool {
        self.statuses > before.statuses || self.completed > before.completed
    }
}

impl BenchClient {
    /// A client of the engine at `base_url`.
    /// A request that takes longer than `timeout` is given up.
    pub fn with_protocol(
        base_url: String,
        verbose: bool,
        protocol: Protocol,
        timeout: Duration,
    ) -> Self {
        let http = HttpClient::builder()
            .timeout(timeout)
            .tcp_nodelay(true) // deliver each streamed token promptly, no Nagle batching
            .build()
            .expect("Failed to create HTTP client");
        Self {
            base_url,
            http,
            verbose,
            protocol,
            num_gpu: None,
            timeout,
            top_logprobs: None,
        }
    }

    /// Ask for the log-probability of each generated token and of the `n` most likely tokens.
    pub fn set_top_logprobs(&mut self, n: Option<u8>) {
        self.top_logprobs = n;
    }

    /// Force `num_gpu` in the Ollama options (e.g. 0 for a CPU-only bench).
    pub fn set_num_gpu(&mut self, num_gpu: Option<usize>) {
        self.num_gpu = num_gpu;
    }

    /// Generate one image and time it end to end. `size` is `(width, height)`; `seed` fixes the
    /// pipeline so repeated runs can be checked for determinism. OpenAI dialect
    /// (`POST /v1/images/generations`), which loken and image-serving vLLM both speak.
    pub async fn generate_image(
        &self,
        model: &str,
        prompt: &str,
        size: (u32, u32),
        seed: u64,
    ) -> Result<ImageMetrics, String> {
        let url = format!("{}/v1/images/generations", self.base_url);
        let body = serde_json::json!({
            "model": model,
            "prompt": prompt,
            "size": format!("{}x{}", size.0, size.1),
            "n": 1,
            "seed": seed,
            "response_format": "b64_json",
        });
        self.log_request("POST", &url, &body);
        let t0 = Instant::now();
        let resp = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("image request: {e}"))?;
        let status = resp.status();
        self.log_response_status(&url, status);
        let reply: serde_json::Value =
            resp.json().await.map_err(|e| format!("image reply: {e}"))?;
        let wall_clock_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if !status.is_success() {
            let s = reply.to_string();
            return Err(format!("image {status}: {}", &s[..s.len().min(200)]));
        }
        image_metrics_from(&reply, wall_clock_ms, size)
    }

    /// Synthesize speech and time it end to end. `input` is the text to speak, `voice` the named
    /// voice. OpenAI dialect (`POST /v1/audio/speech`), asking for WAV so the duration is readable
    /// from the header. Returns the real-time factor and how much audio came back.
    pub async fn generate_tts(
        &self,
        model: &str,
        input: &str,
        voice: &str,
    ) -> Result<AudioMetrics, String> {
        let url = format!("{}/v1/audio/speech", self.base_url);
        let body = serde_json::json!({
            "model": model,
            "input": input,
            "voice": voice,
            "response_format": "wav",
        });
        self.log_request("POST", &url, &body);
        let t0 = Instant::now();
        let resp = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("tts request: {e}"))?;
        let status = resp.status();
        self.log_response_status(&url, status);
        let audio = resp.bytes().await.map_err(|e| format!("tts reply: {e}"))?;
        let wall_clock_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if !status.is_success() {
            let n = audio.len().min(200);
            return Err(format!(
                "tts {status}: {}",
                String::from_utf8_lossy(&audio[..n])
            ));
        }
        tts_metrics_from(&audio, wall_clock_ms)
    }

    /// Embed `input` and time it end to end (`POST /v1/embeddings`, the OpenAI dialect every
    /// engine in the bench serves). Returns the width and norm of the vector and the input
    /// tokens per second.
    pub async fn generate_embedding(
        &self,
        model: &str,
        input: &str,
    ) -> Result<EmbedMetrics, String> {
        let url = format!("{}/v1/embeddings", self.base_url);
        let body = serde_json::json!({ "model": model, "input": input });
        self.log_request("POST", &url, &body);
        let t0 = Instant::now();
        let resp = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("embedding request: {e}"))?;
        let status = resp.status();
        self.log_response_status(&url, status);
        let reply: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("embedding reply: {e}"))?;
        let wall_clock_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if !status.is_success() {
            let s = reply.to_string();
            return Err(format!("embedding {status}: {}", &s[..s.len().min(200)]));
        }
        embed_metrics_from(&reply, wall_clock_ms)
    }

    /// Generate music or a sound effect from a text prompt and time it end to end
    /// (`POST /v1/audio/generations`). Unlike TTS, the reply is a JSON envelope carrying a
    /// base64 WAV in `data[0].b64_json` (the image-generation shape), decoded here so the
    /// duration - and thus the real-time factor - is read from the WAV header. `seconds` asks
    /// the server for a fixed clip length so the throughput is measured against a known target.
    pub async fn generate_music(
        &self,
        model: &str,
        prompt: &str,
        seconds: f64,
    ) -> Result<AudioMetrics, String> {
        use base64::Engine;
        let url = format!("{}/v1/audio/generations", self.base_url);
        let body = serde_json::json!({
            "model": model,
            "prompt": prompt,
            "seconds": seconds,
            "seed": 0,
        });
        self.log_request("POST", &url, &body);
        let t0 = Instant::now();
        let resp = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("music request: {e}"))?;
        let status = resp.status();
        self.log_response_status(&url, status);
        let reply: serde_json::Value =
            resp.json().await.map_err(|e| format!("music reply: {e}"))?;
        let wall_clock_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if !status.is_success() {
            let s = reply.to_string();
            return Err(format!("music {status}: {}", &s[..s.len().min(200)]));
        }
        let b64 = reply
            .get("data")
            .and_then(|d| d.get(0))
            .and_then(|e| e.get("b64_json"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| "music reply has no data[0].b64_json".to_string())?;
        let wav = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| format!("music reply b64 decode: {e}"))?;
        tts_metrics_from(&wav, wall_clock_ms)
    }

    /// Transcribe `audio` and time it end to end. OpenAI dialect (`POST /v1/audio/transcriptions`),
    /// a multipart form with the audio as `file` and the model as `model`; the reply is
    /// `{ "text": ... }`. Returns `(transcript, wall_clock_ms)`; WER is computed by the caller
    /// against a reference it holds.
    pub async fn generate_asr(
        &self,
        model: &str,
        audio: &[u8],
        filename: &str,
    ) -> Result<(String, f64), String> {
        let url = format!("{}/v1/audio/transcriptions", self.base_url);
        let part = reqwest::multipart::Part::bytes(audio.to_vec())
            .file_name(filename.to_string())
            .mime_str("audio/wav")
            .map_err(|e| format!("asr part: {e}"))?;
        let form = reqwest::multipart::Form::new()
            .text("model", model.to_string())
            .part("file", part);
        if self.verbose {
            eprintln!("    --> POST {url} (multipart file={} bytes)", audio.len());
        }
        let t0 = Instant::now();
        let resp = self
            .http
            .post(&url)
            .multipart(form)
            .send()
            .await
            .map_err(|e| format!("asr request: {e}"))?;
        let status = resp.status();
        self.log_response_status(&url, status);
        let reply: serde_json::Value = resp.json().await.map_err(|e| format!("asr reply: {e}"))?;
        let wall_clock_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if !status.is_success() {
            let s = reply.to_string();
            return Err(format!("asr {status}: {}", &s[..s.len().min(200)]));
        }
        let transcript = reply
            .get("text")
            .and_then(|t| t.as_str())
            .ok_or_else(|| {
                let s = reply.to_string();
                format!("no transcript in reply: {}", &s[..s.len().min(200)])
            })?
            .to_string();
        Ok((transcript, wall_clock_ms))
    }

    fn log_request(&self, method: &str, url: &str, body: &impl Serialize) {
        if self.verbose {
            let json = serde_json::to_string_pretty(body).unwrap_or_default();
            eprintln!("    --> {} {}", method, url);
            eprintln!("    --> {}", json);
        }
    }

    fn log_response_status(&self, url: &str, status: reqwest::StatusCode) {
        if self.verbose {
            eprintln!("    <-- {} {}", status, url);
        }
    }

    fn log_response_body(&self, body: &impl std::fmt::Debug) {
        if self.verbose {
            eprintln!("    <-- {:?}", body);
        }
    }

    /// Check if a model exists on the server.
    ///   * Ollama: POST `/api/show`.
    ///   * OpenAI/vLLM: GET `/v1/models` and look for the id (vLLM serves the
    ///     one model it was launched with; an exact id mismatch is tolerated as
    ///     long as the endpoint is reachable and serving something, since users
    ///     often launch with a HF repo id that differs from the bench alias).
    pub async fn model_exists(&self, model: &str) -> bool {
        if self.protocol == Protocol::OpenAI {
            let url = format!("{}/v1/models", self.base_url);
            let resp = match self.http.get(&url).send().await {
                Ok(r) if r.status().is_success() => r,
                _ => return false,
            };
            let v: serde_json::Value = match resp.json().await {
                Ok(v) => v,
                Err(_) => return false,
            };
            let ids: Vec<&str> = v
                .get("data")
                .and_then(|d| d.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| m.get("id").and_then(|i| i.as_str()))
                        .collect()
                })
                .unwrap_or_default();
            // Exact match preferred; otherwise accept any served model so the
            // bench alias need not equal the HF repo id.
            return ids.contains(&model) || !ids.is_empty();
        }
        let url = format!("{}/api/show", self.base_url);
        let body = serde_json::json!({ "model": model });
        match self.http.post(&url).json(&body).send().await {
            Ok(r) => r.status().is_success(),
            Err(_) => false,
        }
    }

    /// Capture model fingerprint via /api/show: returns (modified_at,
    /// parameter_size, quantization_level). Used to tag bench output JSON
    /// so cross-session comparisons can verify model identity: a tag that has been
    /// re-pulled between two runs can point at different weights, and a delta measured
    /// across that is a checkpoint change rather than a code change.
    /// Returns None if the model doesn't exist or /api/show fails.
    pub async fn model_fingerprint(&self, model: &str) -> Option<(String, String, String)> {
        // vLLM has no /api/show equivalent; identity is fixed at server launch.
        if self.protocol == Protocol::OpenAI {
            return None;
        }
        let url = format!("{}/api/show", self.base_url);
        let body = serde_json::json!({ "model": model });
        let resp = self.http.post(&url).json(&body).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let v: serde_json::Value = resp.json().await.ok()?;
        let modified = v
            .get("modified_at")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let params = v
            .pointer("/details/parameter_size")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let quant = v
            .pointer("/details/quantization_level")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if modified.is_empty() && params.is_empty() {
            return None;
        }
        Some((modified, params, quant))
    }

    /// Pull a model from the registry (POST /api/pull), streaming progress to stdout.
    /// Returns Ok when the server says `success`.
    ///
    /// A stream cut before its end sends the pull again.
    /// The server keeps a download going when its client leaves, and the new pull joins it.
    /// A pull that brings no new progress ends with its error.
    /// The client's timeout bounds a silence of the stream, not the length of the pull.
    pub async fn pull_model(&self, model: &str) -> Result<(), String> {
        let http = HttpClient::builder()
            .connect_timeout(self.timeout)
            .read_timeout(self.timeout)
            .build()
            .map_err(|e| format!("Pull client: {}", e))?;
        let mut shown = PullProgress::default();
        loop {
            let before = shown.clone();
            match self.pull_once(&http, model, &mut shown).await {
                PullEnd::Success => {
                    println!();
                    return Ok(());
                }
                PullEnd::Failed(e) => {
                    println!();
                    return Err(e);
                }
                PullEnd::Cut(e) if shown.advanced_from(&before) => {
                    println!();
                    println!("    pull cut ({}), joining it again", e);
                    shown.fresh = true;
                }
                PullEnd::Cut(e) => {
                    println!();
                    return Err(format!("Pull of {} cut without progress: {}", model, e));
                }
            }
        }
    }

    /// Send the pull of `model` once and follow its frames until it ends.
    async fn pull_once(&self, http: &HttpClient, model: &str, shown: &mut PullProgress) -> PullEnd {
        let url = format!("{}/api/pull", self.base_url);
        let body = serde_json::json!({ "name": model, "stream": true });
        let resp = match http.post(&url).json(&body).send().await {
            Ok(r) => r,
            Err(e) => return PullEnd::Cut(format!("Pull request failed: {}", e)),
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return PullEnd::Failed(format!("Pull failed: {} {}", status, text));
        }
        let mut stream = resp.bytes_stream();
        let mut buffer = Vec::new();
        loop {
            let chunk = match stream.next().await {
                Some(Ok(chunk)) => chunk,
                Some(Err(e)) => return PullEnd::Cut(format!("Pull stream error: {}", e)),
                None => return PullEnd::Cut("the stream ended before success".to_string()),
            };
            buffer.extend_from_slice(&chunk);
            while let Some(pos) = buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buffer.drain(..=pos).collect();
                let Ok(obj) = serde_json::from_slice::<serde_json::Value>(&line) else {
                    continue;
                };
                if let Some(end) = shown.take(&obj) {
                    return end;
                }
            }
        }
    }

    /// Ensure a model is available - pull it if not found.
    pub async fn ensure_model(&self, model: &str) -> Result<(), String> {
        if self.model_exists(model).await {
            return Ok(());
        }
        // vLLM serves exactly the model it was launched with; the bench can't
        // pull or swap it. A miss means the server is down or serving a
        // different model - surface that rather than attempting an /api/pull.
        if self.protocol == Protocol::OpenAI {
            return Err(format!(
                "vLLM target at {} is not serving '{}' (start it with `vllm serve {}`)",
                self.base_url, model, model
            ));
        }
        println!("  Model '{}' not found, pulling...", model);
        self.pull_model(model).await
    }

    /// Query /api/ps for the list of models currently loaded on this server.
    /// Returns an empty list if the endpoint is unreachable or returns a
    /// non-JSON body - never an error, since this is best-effort cleanup.
    pub async fn loaded_models(&self) -> Vec<String> {
        let url = format!("{}/api/ps", self.base_url);
        let resp = match self.http.get(&url).send().await {
            Ok(r) if r.status().is_success() => r,
            _ => return Vec::new(),
        };
        let body: serde_json::Value = match resp.json().await {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        body.get("models")
            .and_then(|m| m.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m.get("name").and_then(|n| n.as_str()).map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The format the server runs `model` in, as `/api/ps` reports it under `details`.
    /// A float format (`f32`, `f16`, `bf16`) names the type the weights run in.
    /// A quantized model names its block formats, joined with `+` when it mixes several.
    /// `None` when the server does not say, which is the case of every server but loken.
    pub async fn running_format(&self, model: &str) -> Option<String> {
        let url = format!("{}/api/ps", self.base_url);
        let resp = self.http.get(&url).send().await.ok()?;
        let body: serde_json::Value = resp.json().await.ok()?;
        running_format_of(&body, model)
    }

    /// The digest of the model file the server runs `model` from, as `/api/tags` lists it.
    /// `None` when the server does not list one, which includes the OpenAI dialect.
    pub async fn model_digest(&self, model: &str) -> Option<String> {
        if self.protocol == Protocol::OpenAI {
            return None;
        }
        let url = format!("{}/api/tags", self.base_url);
        let resp = self.http.get(&url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let text = resp.text().await.ok()?;
        model_digest_from(&text, model)
    }

    /// Unload any loaded model by sending empty prompt with keep_alive: 0.
    /// No-op for vLLM: the model is resident for the server's lifetime and
    /// there is no unload API.
    pub async fn unload_model(&self, model: &str) -> Result<(), String> {
        if self.protocol == Protocol::OpenAI {
            return Ok(());
        }
        let url = format!("{}/api/generate", self.base_url);
        // Send keep_alive as a JSON-Value-typed body so we can use the integer
        // form, which every version accepts. The string form is also accepted but has not
        // behaved identically across the versions this was tested against, and an unload
        // that silently does nothing leaves the next cell measuring a contended machine.
        let body = serde_json::json!({
            "model": model,
            "prompt": "",
            "stream": false,
            "keep_alive": 0,
        });
        self.log_request("POST", &url, &body);
        let resp = self.http.post(&url).json(&body).send().await;
        match resp {
            Ok(r) if r.status().is_success() => Ok(()),
            Ok(r) => {
                let status = r.status();
                let text = r.text().await.unwrap_or_default();
                // 404 is fine - model wasn't loaded
                if status.as_u16() == 404 {
                    Ok(())
                } else {
                    Err(format!("Unload returned {}: {}", status, text))
                }
            }
            Err(e) => Err(format!("Unload request failed: {}", e)),
        }
    }

    /// Load a model and return load time metrics. For vLLM the model is
    /// already resident (loaded at server launch), so this just confirms the
    /// server is reachable and reports no load time.
    pub async fn load_model(&self, model: &str) -> Result<(f64, Option<f64>), String> {
        if self.protocol == Protocol::OpenAI {
            return if self.model_exists(model).await {
                Ok((0.0, None))
            } else {
                Err(format!(
                    "vLLM target at {} not reachable / not serving '{}'",
                    self.base_url, model
                ))
            };
        }
        let url = format!("{}/api/generate", self.base_url);
        let req = GenerateRequest {
            model: model.to_string(),
            prompt: String::new(),
            stream: false,
            options: None,
            keep_alive: Some(KEEP_ALIVE.to_string()),
            images: None,
            think: None,
            thinking: None,
            // The load probe sends an empty prompt; there is nothing to wrap either way.
            raw: None,
            logprobs: None,
            top_logprobs: None,
        };
        self.log_request("POST", &url, &req);

        let start = Instant::now();
        let resp = self
            .http
            .post(&url)
            .json(&req)
            .send()
            .await
            .map_err(|e| format!("Load request failed: {}", e))?;

        self.log_response_status(&url, resp.status());
        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            if self.verbose {
                eprintln!("    <-- {}", text);
            }
            return Err(format!("Load failed: {}", text));
        }

        let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
        let body: GenerateResponse = resp
            .json()
            .await
            .map_err(|e| format!("Parse error: {}", e))?;
        self.log_response_body(&body);
        let server_load_ms = body.load_duration.map(|ns| ns as f64 / 1_000_000.0);

        Ok((wall_ms, server_load_ms))
    }

    /// Load an embedding model on an Ollama-dialect server. A model that only embeds refuses
    /// the empty generation `load_model` sends, so it is loaded by an empty `/api/embed`.
    pub async fn load_embedding_model(&self, model: &str) -> Result<(f64, Option<f64>), String> {
        let url = format!("{}/api/embed", self.base_url);
        let body = serde_json::json!({ "model": model, "input": "", "keep_alive": KEEP_ALIVE });
        self.log_request("POST", &url, &body);
        let start = Instant::now();
        let resp = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("Load request failed: {}", e))?;
        self.log_response_status(&url, resp.status());
        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("Load failed: {}", text));
        }
        let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
        let reply: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Parse error: {}", e))?;
        let server_load_ms = reply["load_duration"].as_f64().map(|ns| ns / 1_000_000.0);
        Ok((wall_ms, server_load_ms))
    }

    /// Build the `options` JSON for an Ollama request, including optional num_ctx.
    fn build_options(
        max_tokens: usize,
        num_ctx: Option<usize>,
        session_id: Option<&str>,
        num_gpu: Option<usize>,
    ) -> serde_json::Value {
        let mut opts = serde_json::Map::new();
        opts.insert("num_predict".into(), serde_json::Value::from(max_tokens));
        // Greedy decode for benchmarking: deterministic, reproducible, and it
        // measures pure decode speed. Without an explicit temperature each
        // engine falls back to its own default and runs the full sampling path - softmax,
        // top-k/top-p, multinomial - whose cost differs per implementation and lands inside
        // the decode rate. Temperature 0 is argmax everywhere, which removes that term from
        // the comparison instead of averaging three different ones.
        opts.insert("temperature".into(), serde_json::Value::from(0.0));
        if let Some(ctx) = num_ctx {
            opts.insert("num_ctx".into(), serde_json::Value::from(ctx));
        }
        if let Some(ng) = num_gpu {
            opts.insert("num_gpu".into(), serde_json::Value::from(ng));
        }
        if let Some(sid) = session_id {
            // LOKEN uses session_id for prefix-KV reuse (vision and text).
            // Ollama ignores unknown options, so this is safe to pass to both.
            opts.insert("session_id".into(), serde_json::Value::from(sid));
        }
        serde_json::Value::Object(opts)
    }

    /// Run a single generate request and return metrics. `images` is an optional
    /// slice of base64-encoded JPEGs/PNGs (no `data:` prefix) - vision models
    /// only. For text-only models pass `None`.
    pub async fn generate(
        &self,
        model: &str,
        prompt: &str,
        max_tokens: usize,
        num_ctx: Option<usize>,
        images: Option<&[String]>,
        session_id: Option<&str>,
    ) -> Result<IterationMetrics, String> {
        if self.protocol == Protocol::OpenAI {
            // num_ctx (fixed at server launch) and session_id (no prefix-KV
            // reuse API) don't apply to the OpenAI completions path.
            return self
                .generate_openai(model, prompt, max_tokens, images)
                .await;
        }
        let url = format!("{}/api/generate", self.base_url);
        let req = GenerateRequest {
            model: model.to_string(),
            prompt: prompt.to_string(),
            stream: false,
            options: Some(Self::build_options(
                max_tokens,
                num_ctx,
                session_id,
                self.num_gpu,
            )),
            keep_alive: Some(KEEP_ALIVE.to_string()),
            images: images.map(<[String]>::to_vec),
            think: Some(false),
            thinking: Some(false),
            // Text prompts are continuations and must reach every engine unwrapped, the
            // way vLLM's /v1/completions receives them. Vision prompts are instructions
            // about an image and keep their template - stripping it there would compare
            // a different task, not a fairer one.
            raw: images.is_none().then_some(true),
            logprobs: self.top_logprobs.map(|_| true),
            top_logprobs: self.top_logprobs,
        };
        self.log_request("POST", &url, &req);

        let start = Instant::now();
        let resp = self
            .http
            .post(&url)
            .json(&req)
            .send()
            .await
            .map_err(|e| format!("Generate request failed: {}", e))?;

        let wall_ms = start.elapsed().as_secs_f64() * 1000.0;

        self.log_response_status(&url, resp.status());
        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            if self.verbose {
                eprintln!("    <-- {}", text);
            }
            return Err(format!("Generate failed: {}", text));
        }

        let body: GenerateResponse = resp
            .json()
            .await
            .map_err(|e| format!("Parse error: {}", e))?;
        self.log_response_body(&body);

        // Surface in-band server errors (HTTP 200 with an error string in `response`).
        if let Some(err) = body.as_server_error() {
            return Err(format!("server error: {}", err));
        }
        // A completed response with no token carries no rate to record. A model may end
        // its answer on the first token - a bare instruction can read as a finished
        // document - so the message states the fact, not a fault of the server. Empty
        // prompt requests (used for load/unload) hit a different code path.
        if body.done && body.eval_count.unwrap_or(0) == 0 && body.response.is_empty() {
            return Err("the answer ended before its first token: no rate to record".to_string());
        }

        // Extract metrics from response (all durations in nanoseconds)
        // No stream, no client-observed first token - and vLLM reports none either.
        let ttft_ms = None;
        let prompt_tokens = body.prompt_eval_count;
        let prompt_tok_s = match (body.prompt_eval_count, body.prompt_eval_duration) {
            (Some(count), Some(dur)) if dur > 0 => Some(count as f64 / (dur as f64 / 1e9)),
            _ => None,
        };
        // Without a stream there is no client-side first-token time, so no engine can offer
        // a decode-only rate the others can match. The reported figure is therefore tokens
        // over the client's wall clock - prefill included - on every engine alike, which is
        // the only definition all three can satisfy. It is not a decode rate, and `--stream`
        // is what produces one; the server's own split is kept below as a diagnostic.
        let completion_tok_s = match body.eval_count {
            Some(count) if wall_ms > 0.0 && count > 0 => Some(count as f64 / (wall_ms / 1000.0)),
            _ => None,
        };
        // Length-invariant only where the server reports the split, so it is not part of the
        // cross-engine comparison - vLLM has no equivalent to compare it against.
        let decode_ms_per_token = None;
        let e2e_latency_ms = wall_ms;
        let load_time_ms = body.load_duration.map(|ns| ns as f64 / 1_000_000.0);

        Ok(IterationMetrics {
            server_decode_tok_s: match (body.eval_count, body.eval_duration) {
                (Some(c), Some(d)) if d > 0 => Some(c as f64 / (d as f64 / 1e9)),
                _ => None,
            },
            wall_clock_ms: wall_ms,
            load_time_ms,
            ttft_ms,
            prompt_tokens,
            prompt_tok_s,
            completion_tok_s,
            decode_ms_per_token,
            e2e_latency_ms,
            tokens_generated: body.eval_count,
            content_tokens: None, // non-streaming has no chunk count
            inter_token_latencies_ms: Vec::new(),
            response_preview: Some(truncate_preview(&body.response)),
            response_text: body.response.clone(),
            degenerate: Some(crate::coherence::looks_degenerate(&body.response)),
            first_token_wall_ms: None, // non-streaming has no per-token timing
            logprobs: self.top_logprobs.and(body.logprobs),
        })
    }

    /// Run a streaming generate request and return metrics.
    /// TTFT is measured as wall-clock time to receive the first chunk.
    /// The final chunk contains the full timing fields.
    pub async fn generate_stream(
        &self,
        model: &str,
        prompt: &str,
        max_tokens: usize,
        num_ctx: Option<usize>,
        images: Option<&[String]>,
        session_id: Option<&str>,
    ) -> Result<IterationMetrics, String> {
        if self.protocol == Protocol::OpenAI {
            return self
                .generate_stream_openai(model, prompt, max_tokens, images)
                .await;
        }
        let url = format!("{}/api/generate", self.base_url);
        let req = GenerateRequest {
            model: model.to_string(),
            prompt: prompt.to_string(),
            stream: true,
            options: Some(Self::build_options(
                max_tokens,
                num_ctx,
                session_id,
                self.num_gpu,
            )),
            keep_alive: Some(KEEP_ALIVE.to_string()),
            images: images.map(<[String]>::to_vec),
            think: Some(false),
            thinking: Some(false),
            // Text prompts are continuations and must reach every engine unwrapped, the
            // way vLLM's /v1/completions receives them. Vision prompts are instructions
            // about an image and keep their template - stripping it there would compare
            // a different task, not a fairer one.
            raw: images.is_none().then_some(true),
            logprobs: self.top_logprobs.map(|_| true),
            top_logprobs: self.top_logprobs,
        };
        self.log_request("POST", &url, &req);
        let wants_logprobs = self.top_logprobs.is_some();

        // Stream over a raw TcpStream line reader: it reliably captures the final
        // done line (and thus the server's eval_count/eval_duration, which drives
        // the decode rate) without depending on hyper's chunk-boundary handling,
        // and reads the per-token timestamps used for the ITL diagnostics.
        if self.base_url.starts_with("https://") {
            return Err("the streaming client speaks plain http, not https".to_string());
        }
        let host_port = self
            .base_url
            .trim_end_matches('/')
            .trim_start_matches("http://")
            .to_string();
        let silence = self.timeout;
        let body_bytes = serde_json::to_vec(&req).map_err(|e| format!("serialize: {}", e))?;
        let max_tok = max_tokens;
        let (
            first_chunk_time,
            last_done_line,
            token_count,
            token_times_ms,
            text_acc,
            wall_ms,
            logprobs,
        ) = tokio::task::spawn_blocking(move || -> Result<StreamOutcome, String> {
                use std::io::{BufRead, BufReader, Write};
                use std::net::TcpStream;
                let start = Instant::now();
                let mut sock = TcpStream::connect(&host_port)
                    .map_err(|e| format!("connect {host_port}: {e}"))?;
                sock.set_nodelay(true).ok();
                sock.set_read_timeout(Some(silence)).ok();
                sock.set_write_timeout(Some(silence)).ok();
                // Minimal HTTP/1.1 request. `Connection: close` keeps the framing
                // simple; we stop reading at the done line regardless.
                let head = format!(
                    "POST /api/generate HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body_bytes.len()
                );
                sock.write_all(head.as_bytes()).map_err(|e| format!("write head: {e}"))?;
                sock.write_all(&body_bytes).map_err(|e| format!("write body: {e}"))?;
                sock.flush().ok();

                let mut reader = BufReader::new(sock);
                // Skip HTTP response headers (up to the blank line); capture the status code.
                let mut status: Option<String> = None;
                let mut hl = String::new();
                loop {
                    hl.clear();
                    let n = reader.read_line(&mut hl).map_err(|e| format!("read headers: {e}"))?;
                    if n == 0 {
                        return Err("connection closed during headers".to_string());
                    }
                    if status.is_none() {
                        // "HTTP/1.1 200 OK"
                        status = Some(hl.split(' ').nth(1).unwrap_or("?").to_string());
                    }
                    if hl.trim_end().is_empty() {
                        break;
                    }
                }
                if status.as_deref() != Some("200") {
                    // The engine's reason travels in the body: it is recorded with the status.
                    use std::io::Read;
                    let mut body = String::new();
                    let _ = reader.take(STATUS_BODY_BYTES).read_to_string(&mut body);
                    return Err(format!(
                        "stream HTTP status {}: {}",
                        status.as_deref().unwrap_or("?"),
                        body.trim()
                    ));
                }

                let mut first_chunk_time: Option<f64> = None;
                let mut last_done_line: Option<String> = None;
                let mut token_count: u64 = 0;
                let mut token_times_ms: Vec<f64> = Vec::with_capacity(max_tok);
                let mut text_acc = String::with_capacity(256);
                let mut logprobs: Option<Vec<TokenLogprob>> = None;
                let mut line = String::new();
                loop {
                    line.clear();
                    let n = reader.read_line(&mut line).map_err(|e| format!("Stream read error: {e}"))?;
                    if n == 0 {
                        break; // EOF (Connection: close)
                    }
                    let l = line.trim();
                    // Skip HTTP chunked-transfer framing lines (hex size, CRLF) and
                    // any blank lines: only NDJSON objects start with '{'.
                    if !l.starts_with('{') {
                        continue;
                    }
                    let now = start.elapsed().as_secs_f64() * 1000.0;
                    // Any line may carry log-probabilities, the done line included.
                    if wants_logprobs {
                        if let Ok(LogprobsLine { logprobs: Some(lps) }) = serde_json::from_str(l) {
                            logprobs.get_or_insert_with(Vec::new).extend(lps);
                        }
                    }
                    // Content first: a chunk carrying response/thinking text is a
                    // token even if that text contains `"done":true`. The terminal
                    // stats line always has an EMPTY response -> done branch.
                    if has_nonempty_field(l, "\"response\":\"")
                        || has_nonempty_field(l, "\"thinking\":\"")
                    {
                        // The first token is the first text.
                        if first_chunk_time.is_none() {
                            first_chunk_time = Some(now);
                        }
                        token_count += 1;
                        token_times_ms.push(now);
                        if text_acc.len() < COHERENCE_TEXT_CAP {
                            if let Ok(r) = serde_json::from_str::<GenerateResponse>(l) {
                                if let Some(err) = r.as_server_error() {
                                    return Err(format!("server error: {}", err));
                                } else if !r.response.is_empty() {
                                    text_acc.push_str(&r.response);
                                } else if let Some(t) = r.thinking.as_deref() {
                                    text_acc.push_str(t);
                                }
                            }
                        }
                    } else if l.contains("\"done\":true") || l.contains("\"done\": true") {
                        last_done_line = Some(l.to_string());
                        break; // generation complete - don't wait on EOF / keep-alive
                    }
                }
                let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
                Ok((first_chunk_time, last_done_line, token_count, token_times_ms, text_acc, wall_ms, logprobs))
            })
            .await
            .map_err(|e| format!("stream task panicked: {}", e))??;

        // Final done line carries the server's prompt/eval stats: prefill
        // throughput, TTFT, and the authoritative eval_count/eval_duration used
        // for the decode rate below.
        let last_response: Option<GenerateResponse> = last_done_line
            .as_deref()
            .and_then(|l| serde_json::from_str(l).ok());
        if let Some(ref body) = last_response {
            if let Some(err) = body.as_server_error() {
                return Err(format!("server error: {}", err));
            }
            self.log_response_body(body);
        }
        if token_count == 0 {
            return Err("the answer ended before its first token: no rate to record".to_string());
        }

        let inter_token_latencies_ms: Vec<f64> =
            token_times_ms.windows(2).map(|w| w[1] - w[0]).collect();

        // UNIFORM decode rate across ALL engines: the client-observed first-to-
        // last generated-token span (steady_decode_tok_s). vLLM's /v1 API exposes
        // no server prefill/decode split, so reading the server eval_count/
        // eval_duration here would measure Ollama/loken by a DIFFERENT
        // criterion than vLLM and bias the cross-engine comparison. Every engine
        // is therefore scored by the same client-side rate. The server eval
        // fields are kept only as a fallback when the client span is unusable
        // (<2 tokens or zero span).
        let completion_tok_s = steady_decode_tok_s(&token_times_ms).or_else(|| {
            last_response
                .as_ref()
                .and_then(|b| match (b.eval_count, b.eval_duration) {
                    (Some(c), Some(d)) if d > 0 => Some(c as f64 / (d as f64 / 1e9)),
                    _ => None,
                })
        });
        let decode_ms_per_token = completion_tok_s.map(|t| 1000.0 / t);
        let server_decode_tok_s =
            last_response
                .as_ref()
                .and_then(|b| match (b.eval_count, b.eval_duration) {
                    (Some(c), Some(d)) if d > 0 => Some(c as f64 / (d as f64 / 1e9)),
                    _ => None,
                });

        let ttft_ms = last_response
            .as_ref()
            .and_then(|b| b.prompt_eval_duration.map(|ns| ns as f64 / 1e6));
        // Reported TTFT is the CLIENT's time to the first chunk, on every engine. The
        // server's prefill duration excludes queueing, scheduling and the HTTP hop, and
        // vLLM reports no equivalent - comparing one against the other measures the
        // bookkeeping rather than the engines.
        let _server_prefill_ms = ttft_ms;
        let ttft_ms = first_chunk_time;
        let prompt_tokens = last_response.as_ref().and_then(|b| b.prompt_eval_count);
        let prompt_tok_s = last_response.as_ref().and_then(|b| {
            match (b.prompt_eval_count, b.prompt_eval_duration) {
                (Some(count), Some(dur)) if dur > 0 => Some(count as f64 / (dur as f64 / 1e9)),
                _ => None,
            }
        });
        let eval_count = last_response
            .as_ref()
            .and_then(|b| b.eval_count)
            .unwrap_or(token_count);
        // End-to-end is the client's wall clock on every engine, for the same reason.
        let e2e_latency_ms = wall_ms;
        let load_time_ms = last_response
            .as_ref()
            .and_then(|b| b.load_duration.map(|ns| ns as f64 / 1e6));

        Ok(IterationMetrics {
            server_decode_tok_s,
            wall_clock_ms: wall_ms,
            load_time_ms,
            ttft_ms,
            prompt_tokens,
            prompt_tok_s,
            completion_tok_s,
            decode_ms_per_token,
            e2e_latency_ms,
            tokens_generated: Some(eval_count),
            content_tokens: Some(token_count),
            inter_token_latencies_ms,
            response_preview: Some(truncate_preview(&text_acc)),
            response_text: text_acc.clone(),
            degenerate: Some(crate::coherence::looks_degenerate(&text_acc)),
            first_token_wall_ms: token_times_ms.first().copied(),
            logprobs,
        })
    }

    // OpenAI /v1/completions path (vLLM) --------------------------------------

    /// Non-streaming OpenAI completion. The completions API reports token
    /// counts (`usage`) but no prefill/decode timing split, so decode rate is
    /// derived from wall-clock (which still includes prefill - prefer
    /// `generate_stream_openai` / `--stream` for a fair decode number).
    async fn generate_openai(
        &self,
        model: &str,
        prompt: &str,
        max_tokens: usize,
        images: Option<&[String]>,
    ) -> Result<IterationMetrics, String> {
        if images.is_some() {
            return Err("vLLM vision benchmarking via --vllm is not supported \
                        (the bench uses the raw /v1/completions text path)"
                .to_string());
        }
        let url = format!("{}/v1/completions", self.base_url);
        let req = OpenAiCompletionRequest {
            model: model.to_string(),
            prompt: prompt.to_string(),
            max_tokens,
            stream: false,
            temperature: 0.0,
            stream_options: None,
            logprobs: self.top_logprobs,
        };
        self.log_request("POST", &url, &req);

        let start = Instant::now();
        let resp = self
            .http
            .post(&url)
            .json(&req)
            .send()
            .await
            .map_err(|e| format!("Completion request failed: {}", e))?;
        let wall_ms = start.elapsed().as_secs_f64() * 1000.0;

        self.log_response_status(&url, resp.status());
        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            if self.verbose {
                eprintln!("    <-- {}", text);
            }
            return Err(format!("Completion failed: {}", text));
        }
        let body: OpenAiCompletionResponse = resp
            .json()
            .await
            .map_err(|e| format!("Parse error: {}", e))?;
        self.log_response_body(&body);

        let text = body
            .choices
            .first()
            .map(|c| c.text.clone())
            .unwrap_or_default();
        let logprobs = self.top_logprobs.and_then(|_| {
            body.choices
                .first()
                .and_then(|c| c.logprobs.as_ref())
                .map(CompletionLogprobs::entries)
        });
        let usage = body.usage.unwrap_or_default();
        let completion_tokens = usage.completion_tokens.unwrap_or(0);
        if completion_tokens == 0 && text.is_empty() {
            return Err("vLLM returned 0 completion tokens".to_string());
        }
        // Same definition as the Ollama path takes without a stream: tokens over the
        // client's wall clock, prefill included. Use `--stream` for a decode rate.
        let completion_tok_s = if wall_ms > 0.0 && completion_tokens > 0 {
            Some(completion_tokens as f64 / (wall_ms / 1000.0))
        } else {
            None
        };

        Ok(IterationMetrics {
            // The OpenAI surface publishes no prefill/decode split.
            server_decode_tok_s: None,
            wall_clock_ms: wall_ms,
            load_time_ms: None,
            ttft_ms: None,
            prompt_tokens: usage.prompt_tokens,
            prompt_tok_s: None,
            completion_tok_s,
            decode_ms_per_token: None,
            e2e_latency_ms: wall_ms,
            tokens_generated: Some(completion_tokens),
            content_tokens: None,
            inter_token_latencies_ms: Vec::new(),
            response_preview: Some(truncate_preview(&text)),
            response_text: text.clone(),
            degenerate: Some(crate::coherence::looks_degenerate(&text)),
            first_token_wall_ms: None, // non-streaming has no per-token timing
            logprobs,
        })
    }

    /// Streaming OpenAI completion (SSE). Measures real TTFT (time to first
    /// content chunk) and derives the decode rate from generation-only
    /// wall-clock (wall - TTFT), mirroring the Ollama streaming fallback so the
    /// two protocols are compared on the same length-invariant basis. Token
    /// counts come from the final `usage` chunk (`stream_options.include_usage`).
    async fn generate_stream_openai(
        &self,
        model: &str,
        prompt: &str,
        max_tokens: usize,
        images: Option<&[String]>,
    ) -> Result<IterationMetrics, String> {
        if images.is_some() {
            return Err("vLLM vision benchmarking via --vllm is not supported \
                        (the bench uses the raw /v1/completions text path)"
                .to_string());
        }
        let url = format!("{}/v1/completions", self.base_url);
        let req = OpenAiCompletionRequest {
            model: model.to_string(),
            prompt: prompt.to_string(),
            max_tokens,
            stream: true,
            temperature: 0.0,
            stream_options: Some(serde_json::json!({ "include_usage": true })),
            logprobs: self.top_logprobs,
        };
        self.log_request("POST", &url, &req);

        let start = Instant::now();
        let resp = self
            .http
            .post(&url)
            .json(&req)
            .send()
            .await
            .map_err(|e| format!("Stream request failed: {}", e))?;

        self.log_response_status(&url, resp.status());
        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            if self.verbose {
                eprintln!("    <-- {}", text);
            }
            return Err(format!("Stream failed: {}", text));
        }

        let mut stream = resp.bytes_stream();
        let mut first_chunk_time: Option<f64> = None;
        let mut token_count: u64 = 0;
        let mut usage: Option<OpenAiUsage> = None;
        let mut buffer = String::new();
        let mut token_times_ms: Vec<f64> = Vec::with_capacity(max_tokens);
        let mut text_acc = String::with_capacity(256);
        let mut logprobs: Option<Vec<TokenLogprob>> = None;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| format!("Stream read error: {}", e))?;
            buffer.push_str(&String::from_utf8_lossy(&chunk));

            // SSE frames are separated by newlines; each data line is
            // `data: {json}` or the terminal `data: [DONE]`.
            while let Some(newline_pos) = buffer.find('\n') {
                let line = buffer[..newline_pos].trim().to_string();
                buffer = buffer[newline_pos + 1..].to_string();
                let payload = match line.strip_prefix("data:") {
                    Some(p) => p.trim(),
                    None => continue, // blank lines / comments
                };
                if payload.is_empty() || payload == "[DONE]" {
                    continue;
                }
                let parsed: OpenAiCompletionChunk = match serde_json::from_str(payload) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                if let Some(u) = parsed.usage {
                    usage = Some(u); // final usage chunk
                }
                if self.top_logprobs.is_some() {
                    if let Some(lps) = parsed.choices.first().and_then(|c| c.logprobs.as_ref()) {
                        logprobs.get_or_insert_with(Vec::new).extend(lps.entries());
                    }
                }
                let delta = parsed
                    .choices
                    .first()
                    .map(|c| c.text.as_str())
                    .unwrap_or("");
                if !delta.is_empty() {
                    if first_chunk_time.is_none() {
                        first_chunk_time = Some(start.elapsed().as_secs_f64() * 1000.0);
                    }
                    token_count += 1;
                    token_times_ms.push(start.elapsed().as_secs_f64() * 1000.0);
                    if text_acc.len() < COHERENCE_TEXT_CAP {
                        text_acc.push_str(delta);
                    }
                }
            }
        }

        let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
        let inter_token_latencies_ms: Vec<f64> =
            token_times_ms.windows(2).map(|w| w[1] - w[0]).collect();

        let completion_tokens = usage
            .as_ref()
            .and_then(|u| u.completion_tokens)
            .unwrap_or(token_count);
        if completion_tokens == 0 {
            return Err("vLLM streaming returned 0 tokens".to_string());
        }
        // UNIFORM decode rate - identical definition to the Ollama-protocol path
        // (first-to-last generated token, client-side), so vLLM is measured by
        // exactly the same criterion as Ollama and LOKEN.
        let completion_tok_s = steady_decode_tok_s(&token_times_ms);
        let decode_ms_per_token = completion_tok_s.map(|t| 1000.0 / t);

        Ok(IterationMetrics {
            // The OpenAI surface publishes no prefill/decode split.
            server_decode_tok_s: None,
            wall_clock_ms: wall_ms,
            load_time_ms: None,
            ttft_ms: first_chunk_time,
            prompt_tokens: usage.as_ref().and_then(|u| u.prompt_tokens),
            prompt_tok_s: None,
            completion_tok_s,
            decode_ms_per_token,
            e2e_latency_ms: wall_ms,
            tokens_generated: Some(completion_tokens),
            content_tokens: Some(token_count),
            inter_token_latencies_ms,
            response_preview: Some(truncate_preview(&text_acc)),
            response_text: text_acc.clone(),
            degenerate: Some(crate::coherence::looks_degenerate(&text_acc)),
            first_token_wall_ms: token_times_ms.first().copied(),
            logprobs,
        })
    }
}

/// Take the first ~120 chars of a model's output and squash whitespace.
/// Used only for the per-cell coherence preview - never affects metrics.
fn truncate_preview(s: &str) -> String {
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed: String = collapsed.chars().take(120).collect();
    if collapsed.chars().count() > 120 {
        format!("{trimmed}...")
    } else {
        trimmed
    }
}

/// Uniform decode-rate criterion used for EVERY engine (Ollama, LOKEN,
/// vLLM): tokens-after-the-first divided by the client-observed wall time from
/// the first to the last generated token. It deliberately ignores any
/// server-reported timing field, so every engine is judged by the same clock rather than by
/// its own bookkeeping, and it excludes prefill/TTFT by starting the
/// clock at the first token. Accuracy depends on the read loop not throttling
/// the stream - hence the lean reader in `generate_stream`.
fn steady_decode_tok_s(token_times_ms: &[f64]) -> Option<f64> {
    if token_times_ms.len() < 2 {
        return None;
    }
    let span_ms = token_times_ms[token_times_ms.len() - 1] - token_times_ms[0];
    if span_ms <= 0.0 {
        return None;
    }
    Some((token_times_ms.len() as f64 - 1.0) / (span_ms / 1000.0))
}

/// Cheap test for a non-empty JSON string field, e.g. `field_pat = "\"response\":\""`.
/// Avoids a full per-token deserialize in the streaming hot loop (a heavy
/// per-token parse would itself set the read cadence and under-report fast
/// engines). `field_pat` must be a literal so there is no per-call allocation.
fn has_nonempty_field(line: &str, field_pat: &str) -> bool {
    line.find(field_pat)
        .is_some_and(|i| line.as_bytes().get(i + field_pat.len()) != Some(&b'"'))
}

#[cfg(test)]
mod image_tests {
    use super::*;

    #[test]
    fn image_metrics_read_a_reply_and_are_deterministic() {
        use base64::Engine;
        let raw = b"some decoded image bytes";
        let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
        let reply = serde_json::json!({ "data": [ { "b64_json": b64 } ] });
        let m = image_metrics_from(&reply, 500.0, (64, 64)).unwrap();
        assert_eq!(m.bytes, raw.len());
        assert_eq!((m.width, m.height), (64, 64));
        // 64*64 px over 0.5 s, in megapixels/s.
        assert!((m.megapixels_per_s - (4096.0 / 1e6 / 0.5)).abs() < 1e-9);
        // Same bytes -> same digest.
        let again = image_metrics_from(&reply, 500.0, (64, 64)).unwrap();
        assert_eq!(m.digest, again.digest);
        // A reply with no image errors rather than panics.
        assert!(image_metrics_from(&serde_json::json!({ "data": [] }), 500.0, (64, 64)).is_err());
    }

    #[test]
    fn embed_metrics_read_the_vector_and_the_token_rate() {
        let reply = serde_json::json!({
            "data": [{ "embedding": [3.0, 4.0] }],
            "usage": { "prompt_tokens": 10 }
        });
        let m = embed_metrics_from(&reply, 500.0).unwrap();
        assert_eq!(m.dims, 2);
        assert!((m.norm - 5.0).abs() < 1e-9);
        assert_eq!(m.prompt_tokens, Some(10));
        assert!((m.tokens_per_s.unwrap() - 20.0).abs() < 1e-9);
    }

    #[test]
    fn embed_metrics_refuse_a_vector_that_is_not_one() {
        for vector in [serde_json::json!([]), serde_json::json!([0.0, 0.0])] {
            let reply = serde_json::json!({ "data": [{ "embedding": vector }] });
            assert!(embed_metrics_from(&reply, 1.0).is_err());
        }
        assert!(embed_metrics_from(&serde_json::json!({}), 1.0).is_err());
    }

    #[test]
    fn tts_metrics_read_a_wav_duration_and_rtf() {
        // A 1-second mono 16-bit 8000 Hz WAV: byte_rate = 8000*1*2, data = byte_rate bytes.
        let (rate, channels, bits) = (8000u32, 1u16, 16u16);
        let byte_rate = rate * channels as u32 * (bits as u32 / 8);
        let data_size = byte_rate; // one second
        let mut w = Vec::new();
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&(36 + data_size).to_le_bytes());
        w.extend_from_slice(b"WAVE");
        w.extend_from_slice(b"fmt ");
        w.extend_from_slice(&16u32.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes()); // PCM
        w.extend_from_slice(&channels.to_le_bytes());
        w.extend_from_slice(&rate.to_le_bytes());
        w.extend_from_slice(&byte_rate.to_le_bytes());
        w.extend_from_slice(&(channels * bits / 8).to_le_bytes());
        w.extend_from_slice(&bits.to_le_bytes());
        w.extend_from_slice(b"data");
        w.extend_from_slice(&data_size.to_le_bytes());
        w.resize(w.len() + data_size as usize, 0);
        let m = tts_metrics_from(&w, 500.0).unwrap();
        assert!((m.audio_seconds - 1.0).abs() < 1e-6);
        // one second of audio produced in half a second of wall time.
        assert!((m.real_time_factor - 2.0).abs() < 1e-6);
        assert!(tts_metrics_from(b"not a wav at all", 500.0).is_err());
    }

    #[test]
    fn word_error_rate_counts_substitutions_insertions_deletions() {
        // Identical (bar case/punctuation) is zero error.
        assert!(
            (word_error_rate("The quick brown fox.", "the quick brown fox") - 0.0).abs() < 1e-9
        );
        // One substitution over four reference words.
        assert!((word_error_rate("the quick red fox", "the quick brown fox") - 0.25).abs() < 1e-9);
        // One deletion over four.
        assert!((word_error_rate("the quick fox", "the quick brown fox") - 0.25).abs() < 1e-9);
        // Empty hypothesis against a four-word reference is total error.
        assert!((word_error_rate("", "the quick brown fox") - 1.0).abs() < 1e-9);
    }

    #[test]
    fn asr_metrics_carry_wer_when_a_reference_is_given() {
        let m = asr_metrics_from(
            "hello world".to_string(),
            1000.0,
            b"not a wav",
            Some("hello there"),
        );
        assert_eq!(m.transcript, "hello world");
        // One substitution over two words.
        assert_eq!(m.wer, Some(0.5));
        // No reference -> no WER, and a non-WAV input yields zero audio seconds, not a panic.
        let m2 = asr_metrics_from("x".to_string(), 1000.0, b"not a wav", None);
        assert_eq!(m2.wer, None);
        assert_eq!(m2.audio_seconds, 0.0);
    }

    /// A server on a free port that answers its connections in turn, each with its script, and
    /// hangs up after each.
    /// It gives back its address and each request it read.
    fn serve_each(scripts: Vec<Vec<&'static str>>) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for script in scripts {
                let Ok((mut sock, _)) = listener.accept() else {
                    return;
                };
                // The head, then the body its length names.
                let mut got = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = sock.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&got).to_ascii_lowercase();
                    if let Some(at) = text.find("\r\n\r\n") {
                        let len = text
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if got.len() >= at + 4 + len {
                            break;
                        }
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&got).to_string());
                for piece in script {
                    let _ = sock.write_all(piece.as_bytes());
                }
                let _ = sock.flush();
            }
        });
        (format!("http://{addr}"), rx)
    }

    const PULL_HEAD: &str =
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n";

    /// A pull whose stream is cut is sent again, and the second one joins the download.
    /// It ends at `success`.
    #[tokio::test]
    async fn a_cut_pull_is_sent_again_and_ends_at_success() {
        let (url, requests) = serve_each(vec![
            vec![
                PULL_HEAD,
                "{\"status\":\"downloading\",\"total\":100,\"completed\":10}\n",
            ],
            vec![
                PULL_HEAD,
                "{\"status\":\"downloading\",\"total\":100,\"completed\":60}\n",
                "{\"status\":\"success\"}\n",
            ],
        ]);
        let client =
            BenchClient::with_protocol(url, false, Protocol::Ollama, Duration::from_secs(10));
        client
            .pull_model("m:1b")
            .await
            .expect("the second pull ends at success");
        let sent: Vec<String> = requests.try_iter().collect();
        assert_eq!(sent.len(), 2);
        assert!(sent
            .iter()
            .all(|r| r.starts_with("POST /api/pull") && r.contains("\"m:1b\"")));
    }

    /// A pull the server says failed ends with its error, and is not sent again.
    /// A pull cut again without new progress ends with the cut.
    #[tokio::test]
    async fn a_failed_or_stalled_pull_ends() {
        let (url, requests) = serve_each(vec![
            vec![
                PULL_HEAD,
                "{\"status\":\"error\",\"error\":\"no such model\"}\n",
            ],
            vec![
                PULL_HEAD,
                "{\"status\":\"downloading\",\"total\":100,\"completed\":10}\n",
            ],
            vec![
                PULL_HEAD,
                "{\"status\":\"downloading\",\"total\":100,\"completed\":10}\n",
            ],
        ]);
        let client =
            BenchClient::with_protocol(url, false, Protocol::Ollama, Duration::from_secs(10));
        let e = client.pull_model("m").await.unwrap_err();
        assert!(e.contains("no such model"), "{e}");
        assert_eq!(requests.try_iter().count(), 1);
        let e = client.pull_model("m").await.unwrap_err();
        assert!(e.contains("without progress"), "{e}");
        assert_eq!(requests.try_iter().count(), 2);
    }

    /// A one-shot HTTP server on a free port.
    /// The connection gets `script` written to it, a piece at a time with `pause` between them.
    /// The connection then stays open for `hold`.
    /// Reads one HTTP request from `sock`: its headers, then the body its `Content-Length` names.
    fn read_request(sock: &mut std::net::TcpStream) -> std::io::Result<()> {
        use std::io::Read;
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        let end = loop {
            if let Some(at) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
            let n = sock.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            got.extend_from_slice(&buf[..n]);
        };
        let head = String::from_utf8_lossy(&got[..end]).to_ascii_lowercase();
        let body = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        while got.len() < end + body {
            let n = sock.read(&mut buf)?;
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        Ok(())
    }

    fn serve_once(script: Vec<&'static str>, pause: Duration, hold: Duration) -> String {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            // The whole request is read before the answer.
            // A socket closed with unread bytes is reset, and the client sees an error.
            let _ = read_request(&mut sock);
            for piece in script {
                let _ = sock.write_all(piece.as_bytes());
                let _ = sock.flush();
                std::thread::sleep(pause);
            }
            std::thread::sleep(hold);
        });
        format!("http://{addr}")
    }

    /// The first token is the first text.
    /// A stream line with no text does not start the clock.
    #[tokio::test]
    async fn the_first_token_time_starts_at_the_first_text() {
        let url = serve_once(
            vec![
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\r\n",
                "{\"response\":\"\",\"done\":false}\n",
                "{\"response\":\"hi\",\"done\":false}\n",
                "{\"response\":\"\",\"done\":true,\"eval_count\":1,\"eval_duration\":1000000}\n",
            ],
            Duration::from_millis(300),
            Duration::from_millis(0),
        );
        let client =
            BenchClient::with_protocol(url, false, Protocol::Ollama, Duration::from_secs(10));
        let m = client
            .generate_stream("m", "p", 8, None, None, None)
            .await
            .expect("the stream ends on its done line");
        assert!(
            m.first_token_wall_ms.unwrap_or(0.0) >= 500.0,
            "first token at {:?} ms, after the empty line and the first pause",
            m.first_token_wall_ms
        );
    }

    /// A whole `/api/generate` body carries 1 entry per token in `logprobs`.
    #[test]
    fn a_whole_generate_body_gives_its_logprobs() {
        let body: GenerateResponse = serde_json::from_str(
            r#"{"model":"m","created_at":"2026-11-13T22:00:00Z","response":" a cat","done":true,
            "done_reason":"length","eval_count":2,"eval_duration":1000000,
            "logprobs":[
              {"token":" a","logprob":-0.25,"bytes":[32,97],"top_logprobs":[
                {"token":" a","logprob":-0.25,"bytes":[32,97]},
                {"token":" the","logprob":-1.75,"bytes":[32,116,104,101]}]},
              {"token":" cat","logprob":-2.0,"bytes":[32,99,97,116],"top_logprobs":[
                {"token":" dog","logprob":-1.5,"bytes":[32,100,111,103]},
                {"token":" cat","logprob":-2.0,"bytes":[32,99,97,116]}]}]}"#,
        )
        .expect("a body with log-probabilities");
        let lps = body.logprobs.expect("the entries");
        assert_eq!(lps.len(), 2);
        assert_eq!(lps[1].token, " cat");
        assert_eq!(lps[1].top_logprobs[0].token, " dog");
        let bare: GenerateResponse =
            serde_json::from_str(r#"{"model":"m","response":"x","done":true}"#)
                .expect("a body without log-probabilities");
        assert!(bare.logprobs.is_none());
    }

    /// A `/v1/completions` choice carries parallel arrays.
    /// They become 1 entry per token, the alternatives sorted from the most likely.
    #[test]
    fn a_completions_choice_gives_its_logprobs() {
        let body: OpenAiCompletionResponse = serde_json::from_str(
            r#"{"id":"cmpl-1","object":"text_completion","created":1,"model":"m",
            "choices":[{"index":0,"text":" a cat","finish_reason":"length",
              "logprobs":{"text_offset":[0,2],"token_logprobs":[-0.25,-2.0],
                "tokens":[" a"," cat"],
                "top_logprobs":[{" the":-1.75," a":-0.25},{" cat":-2.0," dog":-1.5}]}}],
            "usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6}}"#,
        )
        .expect("a completion with log-probabilities");
        let lps = body.choices[0]
            .logprobs
            .as_ref()
            .expect("the arrays")
            .entries();
        assert_eq!(lps.len(), 2);
        assert_eq!(lps[0].token, " a");
        assert_eq!(lps[0].logprob, -0.25);
        assert_eq!(lps[0].top_logprobs[0].token, " a");
        assert_eq!(lps[1].top_logprobs[0].token, " dog");
        let cut = CompletionLogprobs {
            tokens: vec!["a".into(), "b".into()],
            token_logprobs: vec![Some(-1.0), None],
            top_logprobs: vec![None, None],
        };
        assert_eq!(cut.entries().len(), 1, "the entries stop at a null");
    }

    /// The log-probabilities of a stream are gathered over its lines, the done line included.
    #[tokio::test]
    async fn a_stream_gathers_its_logprobs() {
        let url = serve_once(
            vec![
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\r\n",
                "{\"model\":\"m\",\"response\":\" a\",\"done\":false,\"logprobs\":[{\"token\":\" a\",\"logprob\":-0.25,\"top_logprobs\":[{\"token\":\" a\",\"logprob\":-0.25}]}]}\n",
                "{\"model\":\"m\",\"response\":\" cat\",\"done\":false,\"logprobs\":[{\"token\":\" cat\",\"logprob\":-2.0,\"top_logprobs\":[{\"token\":\" dog\",\"logprob\":-1.5}]}]}\n",
                "{\"response\":\"\",\"done\":true,\"eval_count\":3,\"eval_duration\":1000000,\"logprobs\":[{\"token\":\"\",\"logprob\":-0.5,\"top_logprobs\":[]}]}\n",
            ],
            Duration::from_millis(10),
            Duration::from_millis(0),
        );
        let mut client =
            BenchClient::with_protocol(url, false, Protocol::Ollama, Duration::from_secs(10));
        client.set_top_logprobs(Some(1));
        let m = client
            .generate_stream("m", "p", 8, None, None, None)
            .await
            .expect("the stream ends on its done line");
        let lps = m.logprobs.expect("the entries");
        let tokens: Vec<&str> = lps.iter().map(|e| e.token.as_str()).collect();
        assert_eq!(tokens, [" a", " cat", ""]);
        assert_eq!(m.response_text, " a cat");
    }

    /// A run that did not ask for log-probabilities keeps none, even when a line carries them.
    #[tokio::test]
    async fn a_stream_not_asked_keeps_no_logprobs() {
        let url = serve_once(
            vec![
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\r\n",
                "{\"response\":\" a\",\"done\":false,\"logprobs\":[{\"token\":\" a\",\"logprob\":-0.25}]}\n",
                "{\"response\":\"\",\"done\":true,\"eval_count\":1,\"eval_duration\":1000000}\n",
            ],
            Duration::from_millis(10),
            Duration::from_millis(0),
        );
        let client =
            BenchClient::with_protocol(url, false, Protocol::Ollama, Duration::from_secs(10));
        let m = client
            .generate_stream("m", "p", 8, None, None, None)
            .await
            .expect("the stream ends on its done line");
        assert!(m.logprobs.is_none());
    }

    /// A stream that goes silent is given up after the timeout of the client.
    /// An https address is refused.
    #[tokio::test]
    async fn a_silent_stream_times_out_and_https_is_refused() {
        let url = serve_once(
            vec!["HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\r\n"],
            Duration::from_millis(0),
            Duration::from_secs(30),
        );
        let client =
            BenchClient::with_protocol(url, false, Protocol::Ollama, Duration::from_millis(400));
        let started = Instant::now();
        let r = client.generate_stream("m", "p", 8, None, None, None).await;
        assert!(r.is_err(), "a silent stream is an error");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "and it ends at the timeout"
        );
        let tls = BenchClient::with_protocol(
            "https://127.0.0.1:1".to_string(),
            false,
            Protocol::Ollama,
            Duration::from_secs(1),
        );
        let r = tls.generate_stream("m", "p", 8, None, None, None).await;
        assert!(r.unwrap_err().contains("https"));
    }
}

#[cfg(test)]
mod digest_tests {
    use super::*;

    const TAGS: &str = r#"{"models":[
        {"name":"a:latest","model":"a:latest","digest":"sha256:aaa"},
        {"name":"b:latest","model":"b-alias","digest":"sha256:bbb"},
        {"name":"c:latest","model":"c:latest"}]}"#;

    #[test]
    fn a_digest_is_found_by_name() {
        assert_eq!(
            model_digest_from(TAGS, "a:latest").as_deref(),
            Some("sha256:aaa")
        );
    }

    #[test]
    fn a_digest_is_found_by_model() {
        assert_eq!(
            model_digest_from(TAGS, "b-alias").as_deref(),
            Some("sha256:bbb")
        );
    }

    #[test]
    fn an_absent_model_has_no_digest() {
        assert_eq!(model_digest_from(TAGS, "z:latest"), None);
    }

    #[test]
    fn a_listed_model_without_a_digest_has_none() {
        assert_eq!(model_digest_from(TAGS, "c:latest"), None);
    }

    #[test]
    fn malformed_json_has_no_digest() {
        assert_eq!(model_digest_from("not json", "a:latest"), None);
        assert_eq!(model_digest_from("{\"models\":3}", "a:latest"), None);
    }
}

/// The `running_format` of `model` in a `/api/ps` body, which loken puts under `details`.
fn running_format_of(body: &serde_json::Value, model: &str) -> Option<String> {
    body.get("models")?
        .as_array()?
        .iter()
        .find(|m| m.get("name").and_then(|n| n.as_str()) == Some(model))?
        .get("details")?
        .get("running_format")?
        .as_str()
        .map(String::from)
}

#[cfg(test)]
mod running_format_tests {
    use super::running_format_of;

    #[test]
    fn the_format_is_read_from_the_details_of_the_model() {
        let body = serde_json::json!({"models": [
            {"name": "a:1", "details": {"running_format": "q8"}},
            {"name": "b:1", "details": {"running_format": "bf16"}},
        ]});
        assert_eq!(running_format_of(&body, "b:1").as_deref(), Some("bf16"));
        assert_eq!(running_format_of(&body, "c:1"), None);
    }

    /// The body loken sends for a model that is loaded.
    const LOKEN_PS: &str = r#"{"models":[{"name":"Qwen/Qwen3-0.6B","model":"Qwen/Qwen3-0.6B","size":1503300328,"digest":"0000000000000000000000000000000000000000","details":{"format":"safetensors","family":"qwen3","parameter_size":"752M","running_format":"bf16"},"expires_at":"2026-11-12T00:15:37.352523858+00:00","size_vram":1503300328,"context_length":40960}]}"#;

    #[test]
    fn the_body_loken_sends_gives_its_running_format() {
        let body: serde_json::Value = serde_json::from_str(LOKEN_PS).unwrap();
        assert_eq!(
            running_format_of(&body, "Qwen/Qwen3-0.6B").as_deref(),
            Some("bf16")
        );
    }

    #[test]
    fn a_joined_value_is_kept_whole() {
        let body = serde_json::json!({"models": [
            {"name": "a:1", "details": {"format": "gguf", "running_format": "q4_K+q6_K"}},
        ]});
        assert_eq!(
            running_format_of(&body, "a:1").as_deref(),
            Some("q4_K+q6_K")
        );
    }

    #[test]
    fn the_format_of_the_file_is_not_the_running_format() {
        let body = serde_json::json!({"models": [
            {"name": "a:1", "details": {"format": "safetensors"}},
        ]});
        assert_eq!(running_format_of(&body, "a:1"), None);
    }

    #[test]
    fn a_model_without_details_gives_none() {
        let body = serde_json::json!({"models": [{"name": "a:1"}]});
        assert_eq!(running_format_of(&body, "a:1"), None);
        assert_eq!(running_format_of(&serde_json::json!({}), "a:1"), None);
    }

    #[test]
    fn a_server_that_says_nothing_gives_none() {
        let body = serde_json::json!({"models": [{"name": "a:1", "details": {}}]});
        assert_eq!(running_format_of(&body, "a:1"), None);
    }
}
