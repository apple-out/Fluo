use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, RwLock as StdRwLock, mpsc as std_mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use llama_cpp_2::context::params::LlamaContextParams;
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::params::{LlamaModelParams, LlamaSplitMode};
use llama_cpp_2::model::{LlamaChatMessage, LlamaChatTemplate, LlamaModel};
use llama_cpp_2::sampling::LlamaSampler;
use llama_cpp_2::token::logit_bias::LlamaLogitBias;
use llama_cpp_2::token::LlamaToken;
use llama_cpp_2::{LlamaBackendDeviceType, list_llama_ggml_backend_devices};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::ai::PromptContext;
use crate::model::{AppSettings, ContextPair, ModelInfo, SegmentInput, SegmentResult};

pub const DEFAULT_HY_MT2_MODEL_ID: &str = "Hy-MT2-1.8B-Q4_K_M.gguf";
pub const HY_MT2_HIGH_SPEC_MODEL_ID: &str = "Hy-MT2-7B-Q4_K_M.gguf";
pub const HY_MT2_LIGHT_MODEL_ID: &str = "Hy-MT2-1.8B-1.25Bit.gguf";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelFamily {
    HyMt2,
    HyMt3,
    Qwen35,
    Gemma4,
}

#[derive(Debug, Clone, Copy)]
pub struct ModelFamilyCapabilities {
    pub supports_kv_q8: bool,
    pub supports_flash_attn: bool,
    pub prefer_clean_context_per_request: bool,
    pub supports_kv_prefix_reuse: bool,
}

impl ModelFamily {
    pub fn capabilities(self) -> ModelFamilyCapabilities {
        match self {
            Self::HyMt2 | Self::HyMt3 => ModelFamilyCapabilities {
                supports_kv_q8: true,
                supports_flash_attn: true,
                prefer_clean_context_per_request: false,
                supports_kv_prefix_reuse: true,
            },
            Self::Qwen35 => ModelFamilyCapabilities {
                supports_kv_q8: false,
                supports_flash_attn: true,
                prefer_clean_context_per_request: true,
                supports_kv_prefix_reuse: false,
            },
            Self::Gemma4 => ModelFamilyCapabilities {
                supports_kv_q8: true,
                supports_flash_attn: true,
                prefer_clean_context_per_request: false,
                supports_kv_prefix_reuse: true,
            },
        }
    }

    pub fn detect_from_meta(arch: &str, name_or_path: &str, chat_template: &str) -> Self {
        let arch_l = arch.to_ascii_lowercase();
        let name_l = name_or_path.to_ascii_lowercase();
        if arch_l.contains("qwen35") || name_l.contains("qwen3.5") || name_l.contains("qwen35") {
            Self::Qwen35
        } else if arch_l.contains("gemma4")
            || name_l.contains("gemma-4")
            || name_l.contains("gemma4")
        {
            Self::Gemma4
        } else if arch_l.contains("hunyuan") || chat_template.contains("hy_User") {
            if name_l.contains("mt3") || name_l.contains("hy-mt3") {
                Self::HyMt3
            } else {
                Self::HyMt2
            }
        } else if chat_template.contains("<|turn>") {
            Self::Gemma4
        } else if chat_template.contains("<|im_start|>") {
            Self::Qwen35
        } else {
            Self::HyMt2
        }
    }

    pub fn detect(model: &LlamaModel, model_id_or_path: &str) -> Self {
        let arch = model
            .meta_val_str("general.architecture")
            .unwrap_or_default();
        let name = model.meta_val_str("general.name").unwrap_or_default();
        let tmpl = model
            .meta_val_str("tokenizer.chat_template")
            .unwrap_or_default();
        let combined = format!("{name} {model_id_or_path}");
        Self::detect_from_meta(&arch, &combined, &tmpl)
    }

    pub fn is_hy_family(self) -> bool {
        matches!(self, Self::HyMt2 | Self::HyMt3)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct HyMt2ModelSpec {
    pub id: &'static str,
    pub family: ModelFamily,
    pub display_name: &'static str,
    pub tier: &'static str,
    pub repo: &'static str,
    pub filename: &'static str,
    pub expected_bytes: u64,
    pub sha256: &'static str,
    pub description: &'static str,
    pub min_ram_mb: u64,
    pub min_vram_mb: u64,
    pub experimental_kernel_note: Option<&'static str>,
}

pub const HY_MT2_CATALOG: &[HyMt2ModelSpec] = &[
    HyMt2ModelSpec {
        id: "Hy-MT2-1.8B-Q4_K_M.gguf",
        family: ModelFamily::HyMt2,
        display_name: "Hy-MT2 1.8B (Q4_K_M · A16 Bionic / 평균 PC 주력 권장)",
        tier: "1.8b-q4_k_m",
        repo: "tencent/Hy-MT2-1.8B-GGUF",
        filename: "Hy-MT2-1.8B-Q4_K_M.gguf",
        expected_bytes: 1_133_080_448,
        sha256: "dc5f44fcf1fa496ee7ad725982c0c8c553a4de00259b53af84c4b89fb0c06699",
        description: "iPhone 14 Pro / 15(A16 Bionic, 6GB RAM · 앱 메모리 1.3GB 이내) 및 평균 PC 내장그래픽 공통 1순위 · 2차 라노벨 튜닝 적용",
        min_ram_mb: 5_500,
        min_vram_mb: 0,
        experimental_kernel_note: None,
    },
    HyMt2ModelSpec {
        id: "Hy-MT2-1.8B-Q6_K.gguf",
        family: ModelFamily::HyMt2,
        display_name: "Hy-MT2 1.8B (Q6_K · A16 / 평균 PC 고정밀)",
        tier: "1.8b-q6_k",
        repo: "tencent/Hy-MT2-1.8B-GGUF",
        filename: "Hy-MT2-1.8B-Q6_K.gguf",
        expected_bytes: 1_474_785_120,
        sha256: "d98fe604dec1f28f58f80d7d560f7177e584d3b8e5835862687660e5ff97cb40",
        description: "1.37GB 6비트 고정밀 양자화 · A16 Bionic(단일 탭) 및 평균 PC에서 4비트 양자화 어휘 손실을 줄인 고품질 번역 모델",
        min_ram_mb: 6_000,
        min_vram_mb: 0,
        experimental_kernel_note: None,
    },
    HyMt2ModelSpec {
        id: "Hy-MT2-7B-Q4_K_M.gguf",
        family: ModelFamily::HyMt2,
        display_name: "Hy-MT2 7B (Q4_K_M · 고사양 PC 전용)",
        tier: "7b-q4_k_m",
        repo: "tencent/Hy-MT2-7B-GGUF",
        filename: "Hy-MT2-7B-Q4_K_M.gguf",
        expected_bytes: 4_624_648_896,
        sha256: "9f96256500f3fc1ab4d64336b58f52a949a95ad7516b0c229476eef782f9f77b",
        description: "6GB+ 외장 VRAM(NVIDIA GeForce RTX · AMD Radeon RX · Intel Arc) 또는 내장 GPU+CPU 하이브리드 분할 가속용 · 정발본급 품질 (모바일 및 저사양 PC 비권장)",
        min_ram_mb: 12_000,
        min_vram_mb: 6_500,
        experimental_kernel_note: None,
    },
    HyMt2ModelSpec {
        id: "Hy-MT2-1.8B-2Bit.gguf",
        family: ModelFamily::HyMt2,
        display_name: "Hy-MT2 1.8B (2-Bit · A16 다중 탭 / 저전력 초경량)",
        tier: "1.8b-2bit",
        repo: "tencent/Hy-MT2-1.8B-2bit-GGUF",
        filename: "Hy-MT2-1.8B-2Bit.gguf",
        expected_bytes: 600_534_880,
        sha256: "dcc33bbae9b28d923c8c76a64f6157840841d26f8774f3dfd770d5fabeeb1cd7",
        description: "약 572MB 초경량 2-bit 양자화 · iPhone 14 Pro / 15(A16 Bionic) 다중 탭 브라우징 및 저사양 PC 배터리 절약용",
        min_ram_mb: 3_500,
        min_vram_mb: 0,
        experimental_kernel_note: Some(
            "Tencent AngelSlim 2-Bit (STQ 커널 요구 시 Q4_K_M 사용 권장)",
        ),
    },
    HyMt2ModelSpec {
        id: "Hy-MT2-1.8B-1.25Bit.gguf",
        family: ModelFamily::HyMt2,
        display_name: "Hy-MT2 1.8B (1.25-Bit · 극한 경량)",
        tier: "1.8b-1.25bit",
        repo: "tencent/Hy-MT2-1.8B-1.25Bit-GGUF",
        filename: "Hy-MT2-1.8B-1.25Bit.gguf",
        expected_bytes: 461_860_800,
        sha256: "cc497fe8f033b52b3b8b00a7669e9661435432f9d4cd43f7ed24400c01507a93",
        description: "약 440MB AngelSlim 1.25-bit 극한 경량 모델",
        min_ram_mb: 3_000,
        min_vram_mb: 0,
        experimental_kernel_note: Some(
            "Tencent AngelSlim 1.25-Bit (upstream llama.cpp PR #22836 기반 STQ)",
        ),
    },
    HyMt2ModelSpec {
        id: "Hy-MT3-1.8B-Q4_K_M.gguf",
        family: ModelFamily::HyMt3,
        display_name: "Hy-MT3 1.8B (Q4_K_M · 차세대 번역 전용 경량)",
        tier: "mt3-1.8b-q4_k_m",
        repo: "tencent/Hy-MT3-1.8B-GGUF",
        filename: "Hy-MT3-1.8B-Q4_K_M.gguf",
        expected_bytes: 1_348_432_160,
        sha256: "bae6e591103654ff43ef0de7d1492f6e6df1f955505f6bb2cc52e86fc399a942",
        description: "약 1.26GB Tencent Hy-MT3 1.8B 번역 전용 모델 · Hy-MT2 대비 후속 세대 실기 비교용",
        min_ram_mb: 5_500,
        min_vram_mb: 0,
        experimental_kernel_note: None,
    },
    HyMt2ModelSpec {
        id: "Hy-MT3-7B-Q4_K_M.gguf",
        family: ModelFamily::HyMt3,
        display_name: "Hy-MT3 7B (Q4_K_M · 차세대 번역 전용 고사양 PC)",
        tier: "mt3-7b-q4_k_m",
        repo: "tencent/Hy-MT3-7B-GGUF",
        filename: "Hy-MT3-7B-Q4_K_M.gguf",
        expected_bytes: 5_145_531_232,
        sha256: "e08a5098918c6615e1a84fbe714637237bfdc832e17761bdde4bb65878eb17c9",
        description: "약 4.79GB Tencent Hy-MT3 7B 번역 전용 모델 · 고사양 PC GPU/RAM 환경 권장",
        min_ram_mb: 12_000,
        min_vram_mb: 6_500,
        experimental_kernel_note: None,
    },
    HyMt2ModelSpec {
        id: "Qwen3.5-2B-Q4_K_M.gguf",
        family: ModelFamily::Qwen35,
        display_name: "Qwen 3.5 2B (Q4_K_M · 범용 SLM 경량)",
        tier: "qwen35-2b-q4_k_m",
        repo: "unsloth/Qwen3.5-2B-GGUF",
        filename: "Qwen3.5-2B-Q4_K_M.gguf",
        expected_bytes: 1_280_835_840,
        sha256: "aaf42c8b7c3cab2bf3d69c355048d4a0ee9973d48f16c731c0520ee914699223",
        description: "약 1.19GB Qwen 3.5 2B (Gated DeltaNet · 순수 텍스트, non-thinking 프리필 · F16 클린 컨텍스트)",
        min_ram_mb: 5_500,
        min_vram_mb: 0,
        experimental_kernel_note: None,
    },
    HyMt2ModelSpec {
        id: "Qwen3.5-4B-Q4_K_M.gguf",
        family: ModelFamily::Qwen35,
        display_name: "Qwen 3.5 4B (Q4_K_M · 범용 SLM 중급 PC)",
        tier: "qwen35-4b-q4_k_m",
        repo: "unsloth/Qwen3.5-4B-GGUF",
        filename: "Qwen3.5-4B-Q4_K_M.gguf",
        expected_bytes: 2_740_937_888,
        sha256: "00fe7986ff5f6b463e62455821146049db6f9313603938a70800d1fb69ef11a4",
        description: "약 2.55GB Qwen 3.5 4B (순수 텍스트, non-thinking 프리필 · F16 클린 컨텍스트)",
        min_ram_mb: 8_000,
        min_vram_mb: 4_000,
        experimental_kernel_note: None,
    },
    HyMt2ModelSpec {
        id: "Qwen3.5-9B-Q4_K_M.gguf",
        family: ModelFamily::Qwen35,
        display_name: "Qwen 3.5 9B (Q4_K_M · 범용 SLM 고사양 PC)",
        tier: "qwen35-9b-q4_k_m",
        repo: "unsloth/Qwen3.5-9B-GGUF",
        filename: "Qwen3.5-9B-Q4_K_M.gguf",
        expected_bytes: 5_680_522_464,
        sha256: "03b74727a860a56338e042c4420bb3f04b2fec5734175f4cb9fa853daf52b7e8",
        description: "약 5.29GB Qwen 3.5 9B (순수 텍스트, non-thinking 프리필 · 8GB+ VRAM 권장)",
        min_ram_mb: 14_000,
        min_vram_mb: 8_000,
        experimental_kernel_note: None,
    },
    HyMt2ModelSpec {
        id: "gemma-4-E2B-it-Q4_K_M.gguf",
        family: ModelFamily::Gemma4,
        display_name: "Gemma 4 E2B-it (Q4_K_M · 텍스트 전용)",
        tier: "gemma4-e2b-q4_k_m",
        repo: "unsloth/gemma-4-E2B-it-GGUF",
        filename: "gemma-4-E2B-it-Q4_K_M.gguf",
        expected_bytes: 3_106_738_272,
        sha256: "740185b21d22ceb83a11c3aa62ad5842ef32c70f6096d756bbee85a1e4ec34b8",
        description: "약 2.89GB Gemma 4 E2B (PLE 상주 · mmproj 미포함 순수 텍스트 전용)",
        min_ram_mb: 8_000,
        min_vram_mb: 4_000,
        experimental_kernel_note: None,
    },
    HyMt2ModelSpec {
        id: "gemma-4-E4B-it-Q4_K_M.gguf",
        family: ModelFamily::Gemma4,
        display_name: "Gemma 4 E4B-it (Q4_K_M · 고사양 PC 텍스트 전용)",
        tier: "gemma4-e4b-q4_k_m",
        repo: "unsloth/gemma-4-E4B-it-GGUF",
        filename: "gemma-4-E4B-it-Q4_K_M.gguf",
        expected_bytes: 4_977_171_584,
        sha256: "85a896a047553e842f25297ee5b031d64ff30147d9c4af17b1e4b394cd1fab87",
        description: "약 4.64GB Gemma 4 E4B (PLE 상주 · mmproj 미포함 순수 텍스트 전용 · PC 권장)",
        min_ram_mb: 12_000,
        min_vram_mb: 6_500,
        experimental_kernel_note: None,
    },
];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HardwareProfile {
    pub total_ram_mb: u64,
    pub available_ram_mb: u64,
    pub cpu_cores: usize,
    pub cpu_name: Option<String>,
    pub gpu_name: Option<String>,
    pub dedicated_vram_mb: u64,
    pub shared_vram_mb: u64,
    pub is_amd_apu: bool,
    pub npu_available: bool,
    pub npu_name: Option<String>,
    pub vulkan_compiled: bool,
    pub vulkan_available: bool,
    pub active_backend: String,
    pub compute_decision: String,
    pub recommended_tier: String,
    pub recommended_model_id: String,
    pub recommendation_reason: String,
    pub gpu_vendor: String,
    pub is_discrete_gpu: bool,
    pub selected_gpu_device_index: Option<usize>,
    pub cuda_compiled: bool,
    pub cuda_available: bool,
    pub detected_gpus: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HyMt2ModelState {
    pub id: String,
    pub display_name: String,
    pub tier: String,
    pub repo: String,
    pub filename: String,
    pub download_url: String,
    pub expected_bytes: u64,
    pub sha256: String,
    pub description: String,
    pub min_ram_mb: u64,
    pub min_vram_mb: u64,
    pub recommended: bool,
    pub installed: bool,
    pub loaded: bool,
    pub downloading: bool,
    pub file_path: String,
    pub installed_bytes: u64,
    pub partial_bytes: u64,
    pub experimental_kernel_note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelDownloadProgress {
    pub model_id: String,
    pub status: String,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub percent: f64,
    pub speed_mbps: f64,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase", tag = "type")]
pub enum TranslationStreamEvent {
    Started {
        total: usize,
        backend: String,
        model: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        detected_style: Option<String>,
    },
    Segment {
        result: SegmentResult,
    },
    Progress {
        done: usize,
        total: usize,
    },
    Done {
        total: usize,
        uncertain: usize,
    },
    Cancelled {
        message: String,
    },
    Error {
        message: String,
    },
}

#[derive(Clone)]
struct LoadedModelMeta {
    model_id: String,
    backend_label: String,
}

#[derive(Clone)]
struct WorkerModelSpec {
    model_id: String,
    file_path: PathBuf,
    n_gpu_layers: u32,
    preferred_device_index: Option<usize>,
    backend_label: String,
    ctx_size: u32,
    threads: i32,
}

enum WorkerCommand {
    EnsureLoaded {
        spec: WorkerModelSpec,
        reply: tokio::sync::oneshot::Sender<Result<LoadedModelMeta, String>>,
    },
    TranslateBatch {
        spec: WorkerModelSpec,
        segments: Vec<SegmentInput>,
        target_lang: String,
        style: String,
        page_title: Option<String>,
        glossary: Vec<crate::ai::GlossaryRule>,
        history: Vec<ContextPair>,
        cancel: CancellationToken,
        progress_tx: tokio::sync::mpsc::UnboundedSender<SegmentResult>,
        reply: tokio::sync::oneshot::Sender<Result<Vec<ContextPair>, String>>,
    },
    Unload {
        reply: tokio::sync::oneshot::Sender<bool>,
    },
    Shutdown,
}

impl WorkerCommand {
    fn spec(&self) -> Option<&WorkerModelSpec> {
        match self {
            WorkerCommand::EnsureLoaded { spec, .. }
            | WorkerCommand::TranslateBatch { spec, .. } => Some(spec),
            WorkerCommand::Unload { .. } | WorkerCommand::Shutdown => None,
        }
    }

    fn fail_load(self, err: String) {
        match self {
            WorkerCommand::EnsureLoaded { reply, .. } => {
                let _ = reply.send(Err(err));
            }
            WorkerCommand::TranslateBatch { reply, .. } => {
                let _ = reply.send(Err(err));
            }
            WorkerCommand::Unload { reply } => {
                let _ = reply.send(false);
            }
            WorkerCommand::Shutdown => {}
        }
    }
}

static GLOBAL_LLAMA_BACKEND: OnceLock<Result<Arc<LlamaBackend>, String>> = OnceLock::new();

pub struct HyMt2Engine {
    models_dir: PathBuf,
    cached_hardware: OnceLock<HardwareProfile>,
    loaded_meta: Arc<StdRwLock<Option<LoadedModelMeta>>>,
    worker_tx: StdMutex<Option<std_mpsc::Sender<WorkerCommand>>>,
    last_activity_ms: Arc<AtomicU64>,
    active_inference_jobs: Arc<AtomicUsize>,
    download_cancels: Mutex<HashMap<String, CancellationToken>>,
    page_histories: Arc<Mutex<HashMap<String, Vec<ContextPair>>>>,
    page_history_order: Arc<Mutex<Vec<String>>>,
}

impl HyMt2Engine {
    pub fn new(models_dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&models_dir);
        Self {
            models_dir,
            cached_hardware: OnceLock::new(),
            loaded_meta: Arc::new(StdRwLock::new(None)),
            worker_tx: StdMutex::new(None),
            last_activity_ms: Arc::new(AtomicU64::new(now_epoch_ms())),
            active_inference_jobs: Arc::new(AtomicUsize::new(0)),
            download_cancels: Mutex::new(HashMap::new()),
            page_histories: Arc::new(Mutex::new(HashMap::new())),
            page_history_order: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn detect_hardware_cached(&self) -> &HardwareProfile {
        self.cached_hardware.get_or_init(|| self.detect_hardware())
    }

    fn send_worker_command(&self, cmd: WorkerCommand) -> Result<(), String> {
        let existing_tx = self
            .worker_tx
            .lock()
            .map_err(|_| "Hy-MT2 워커 잠금 오류".to_string())?
            .clone();
        if let Some(tx) = existing_tx {
            match tx.send(cmd) {
                Ok(()) => return Ok(()),
                Err(std_mpsc::SendError(unsent)) => {
                    let tx = self.spawn_worker_thread()?;
                    return tx
                        .send(unsent)
                        .map_err(|_| "Hy-MT2 추론 워커에 명령을 전달하지 못했습니다.".to_string());
                }
            }
        }
        let tx = self.spawn_worker_thread()?;
        tx.send(cmd)
            .map_err(|_| "Hy-MT2 추론 워커에 명령을 전달하지 못했습니다.".to_string())
    }

    fn spawn_worker_thread(&self) -> Result<std_mpsc::Sender<WorkerCommand>, String> {
        let backend_arc = self.ensure_backend()?;
        let loaded_meta = Arc::clone(&self.loaded_meta);
        let (tx, rx) = std_mpsc::channel::<WorkerCommand>();
        std::thread::Builder::new()
            .name("hy-mt2-worker".into())
            .spawn(move || run_hy_mt2_worker(rx, backend_arc, loaded_meta))
            .map_err(|e| format!("Hy-MT2 추론 워커 스레드를 시작하지 못했습니다: {e}"))?;
        if let Ok(mut guard) = self.worker_tx.lock() {
            *guard = Some(tx.clone());
        }
        Ok(tx)
    }

    pub async fn clear_page_history(&self, page_url: Option<&str>) {
        let Some(key) = page_url.map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        self.page_histories.lock().await.remove(key);
        self.page_history_order
            .lock()
            .await
            .retain(|existing| existing != key);
    }

    pub fn models_dir(&self) -> &Path {
        &self.models_dir
    }

    fn ensure_backend(&self) -> Result<Arc<LlamaBackend>, String> {
        let res = GLOBAL_LLAMA_BACKEND.get_or_init(|| {
            ensure_safe_vulkan_env();
            LlamaBackend::init()
                .map(Arc::new)
                .map_err(|error| format!("Hy-MT2 추론 백엔드를 초기화하지 못했습니다: {error}"))
        });
        res.clone()
    }

    fn touch_activity(&self) {
        self.last_activity_ms
            .store(now_epoch_ms(), Ordering::Relaxed);
    }

    pub async fn unload(&self) -> bool {
        let has_worker = self.worker_tx.lock().ok().and_then(|g| g.clone()).is_some();
        if !has_worker {
            if let Ok(mut meta) = self.loaded_meta.write() {
                *meta = None;
            }
            return false;
        }
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        if self
            .send_worker_command(WorkerCommand::Unload { reply: reply_tx })
            .is_err()
        {
            return false;
        }
        reply_rx.await.unwrap_or(false)
    }

    pub async fn unload_if_idle(&self, idle_unload_secs: u64) -> bool {
        if idle_unload_secs == 0 {
            return false;
        }
        if self.active_inference_jobs.load(Ordering::Acquire) > 0 {
            return false;
        }
        let last = self.last_activity_ms.load(Ordering::Relaxed);
        let elapsed_ms = now_epoch_ms().saturating_sub(last);
        if elapsed_ms < idle_unload_secs.saturating_mul(1_000) {
            return false;
        }
        let is_loaded = self
            .loaded_meta
            .read()
            .map(|guard| guard.is_some())
            .unwrap_or(false);
        if !is_loaded || self.active_inference_jobs.load(Ordering::Acquire) > 0 {
            return false;
        }
        self.unload().await
    }

    pub async fn loaded_model_info(&self) -> Option<(String, String)> {
        self.loaded_meta.read().ok().and_then(|guard| {
            guard
                .as_ref()
                .map(|item| (item.model_id.clone(), item.backend_label.clone()))
        })
    }

    pub fn detect_hardware(&self) -> HardwareProfile {
        let _ = self.ensure_backend();
        let (total_ram_mb, available_ram_mb) = query_system_memory_mb();
        let cpu_cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let cpu_name = query_cpu_name();
        let (npu_available, mut npu_name) = query_npu_device();
        let dxgi_adapters = query_dxgi_adapters();
        let devices = list_llama_ggml_backend_devices();

        let mut vulkan_available = false;
        let mut cuda_available = false;
        let mut candidates: Vec<GgmlDeviceCandidate> = Vec::new();
        let mut detected_gpus: Vec<String> = Vec::new();

        for dev in devices {
            match dev.device_type {
                LlamaBackendDeviceType::Gpu | LlamaBackendDeviceType::IntegratedGpu => {
                    let label = if dev.description.trim().is_empty() {
                        dev.name.clone()
                    } else {
                        dev.description.clone()
                    };
                    if is_software_gpu_name(&label) || is_software_gpu_name(&dev.name) {
                        continue;
                    }
                    let backend_lower = dev.backend.to_ascii_lowercase();
                    if backend_lower.contains("cuda") {
                        cuda_available = true;
                    } else if backend_lower.contains("vulkan") {
                        vulkan_available = true;
                    }
                    let mem_mb = (dev.memory_total / (1024 * 1024)) as u64;
                    let is_discrete = matches!(dev.device_type, LlamaBackendDeviceType::Gpu);
                    detected_gpus.push(format!(
                        "{label} ({}, {} MiB, {})",
                        dev.backend,
                        mem_mb,
                        if is_discrete { "외장" } else { "내장" }
                    ));
                    candidates.push(GgmlDeviceCandidate {
                        index: dev.index,
                        name: dev.name,
                        description: label,
                        backend: dev.backend,
                        is_discrete,
                        memory_total_mb: mem_mb,
                    });
                }
                LlamaBackendDeviceType::Accelerator => {
                    if npu_name.is_none() && !dev.description.trim().is_empty() {
                        npu_name = Some(dev.description.clone());
                    }
                }
                _ => {}
            }
        }

        let selected_gpu = select_best_ggml_gpu(&candidates);
        if detected_gpus.is_empty() {
            for adapter in &dxgi_adapters {
                let kind = if is_discrete_dxgi_adapter(adapter) {
                    "외장"
                } else {
                    "내장"
                };
                detected_gpus.push(format!(
                    "{} (DXGI, 전용 {} MiB, {})",
                    adapter.name, adapter.dedicated_vram_mb, kind
                ));
            }
        }

        let selected_label = selected_gpu.as_ref().map(|g| g.description.clone());
        let selected_vendor_guess = selected_label
            .as_deref()
            .map(|lbl| detect_gpu_vendor(lbl, None))
            .unwrap_or("none");
        let matched_dxgi = match_dxgi_adapter_for_gpu(
            selected_label.as_deref(),
            selected_vendor_guess,
            &dxgi_adapters,
        );

        let gpu_name = selected_label.or_else(|| matched_dxgi.map(|d| d.name.clone()));
        let gpu_vendor = matched_dxgi
            .map(|d| detect_gpu_vendor(&d.name, Some(d.vendor_id)))
            .or_else(|| gpu_name.as_deref().map(|n| detect_gpu_vendor(n, None)))
            .unwrap_or("none")
            .to_string();

        let gpu_lower = gpu_name.as_deref().unwrap_or("").to_ascii_lowercase();
        let is_discrete_gpu = if let Some(ref best) = selected_gpu {
            if gpu_vendor == "nvidia" {
                true
            } else if is_known_amd_apu_name(&gpu_lower) || is_known_intel_igpu_name(&gpu_lower) {
                false
            } else {
                best.is_discrete || matched_dxgi.is_some_and(is_discrete_dxgi_adapter)
            }
        } else {
            matched_dxgi.is_some_and(is_discrete_dxgi_adapter)
        };

        // AMD APU applies ONLY when the selected GPU is actually an AMD integrated GPU
        // (never when an AMD Ryzen CPU is paired with a discrete NVIDIA/AMD/Intel GPU).
        let is_amd_apu = gpu_vendor == "amd" && !is_discrete_gpu;

        let ggml_vram_mb = selected_gpu
            .as_ref()
            .map(|g| g.memory_total_mb)
            .unwrap_or(0);
        let dxgi_ded_mb = matched_dxgi.map(|d| d.dedicated_vram_mb).unwrap_or(0);
        let shared_vram_mb = matched_dxgi.map(|d| d.shared_vram_mb).unwrap_or(0);
        let dedicated_vram_mb = if dxgi_ded_mb > 0 {
            dxgi_ded_mb
        } else {
            ggml_vram_mb
        };

        let selected_gpu_device_index = selected_gpu.as_ref().map(|g| g.index);
        let selected_backend_lower = selected_gpu
            .as_ref()
            .map(|g| g.backend.to_ascii_lowercase())
            .unwrap_or_default();

        let vulkan_compiled = cfg!(feature = "vulkan");
        let cuda_compiled = cfg!(feature = "cuda");
        let cuda_ready = cuda_available && selected_backend_lower.contains("cuda");
        let vulkan_ready = !cuda_ready
            && vulkan_available
            && (vulkan_compiled || selected_backend_lower.contains("vulkan"));

        let active_backend = if cuda_ready {
            if gpu_vendor == "nvidia" {
                "cuda-nvidia".to_string()
            } else {
                "cuda".to_string()
            }
        } else if vulkan_ready {
            match (gpu_vendor.as_str(), is_discrete_gpu, is_amd_apu) {
                ("nvidia", _, _) => "vulkan-nvidia".to_string(),
                (_, _, true) => "vulkan-amd-apu".to_string(),
                ("amd", true, _) => "vulkan-amd".to_string(),
                ("intel", true, _) => "vulkan-intel".to_string(),
                ("intel", false, _) => "vulkan-intel-igpu".to_string(),
                _ => "vulkan".to_string(),
            }
        } else {
            "cpu".to_string()
        };

        let compute_decision = build_compute_decision_summary(
            &gpu_vendor,
            is_discrete_gpu,
            cuda_ready,
            vulkan_ready,
            is_amd_apu,
            npu_available,
            npu_name.as_deref(),
            gpu_name.as_deref(),
            dedicated_vram_mb,
            shared_vram_mb,
            detected_gpus.len(),
        );

        let (recommended_tier, recommended_model_id, recommendation_reason) =
            recommend_hardware_tier_ext(
                total_ram_mb,
                dedicated_vram_mb,
                shared_vram_mb,
                &gpu_vendor,
                is_discrete_gpu,
                is_amd_apu,
                npu_available,
            );

        HardwareProfile {
            total_ram_mb,
            available_ram_mb,
            cpu_cores,
            cpu_name,
            gpu_name,
            dedicated_vram_mb,
            shared_vram_mb,
            is_amd_apu,
            npu_available: npu_available || npu_name.is_some(),
            npu_name,
            vulkan_compiled,
            vulkan_available,
            active_backend,
            compute_decision,
            recommended_tier: recommended_tier.to_string(),
            recommended_model_id: recommended_model_id.to_string(),
            recommendation_reason,
            gpu_vendor,
            is_discrete_gpu,
            selected_gpu_device_index,
            cuda_compiled,
            cuda_available,
            detected_gpus,
        }
    }

    pub async fn list_models(&self) -> Vec<HyMt2ModelState> {
        let hw = self.detect_hardware_cached();
        let loaded_id = self
            .loaded_meta
            .read()
            .ok()
            .and_then(|guard| guard.as_ref().map(|loaded| loaded.model_id.clone()));
        let active_downloads: Vec<String> =
            self.download_cancels.lock().await.keys().cloned().collect();

        let mut list: Vec<HyMt2ModelState> = HY_MT2_CATALOG
            .iter()
            .map(|spec| {
                let path = self.models_dir.join(spec.filename);
                let part_path = partial_model_path(&path);
                let installed_bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                let partial_bytes = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
                let installed = installed_bytes >= 1_048_576 && path.is_file();
                HyMt2ModelState {
                    id: spec.id.to_string(),
                    display_name: spec.display_name.to_string(),
                    tier: spec.tier.to_string(),
                    repo: spec.repo.to_string(),
                    filename: spec.filename.to_string(),
                    download_url: hf_download_url(spec.repo, spec.filename),
                    expected_bytes: spec.expected_bytes,
                    sha256: spec.sha256.to_string(),
                    description: spec.description.to_string(),
                    min_ram_mb: spec.min_ram_mb,
                    min_vram_mb: spec.min_vram_mb,
                    recommended: spec.id == hw.recommended_model_id,
                    installed,
                    loaded: loaded_id.as_deref() == Some(spec.id),
                    downloading: active_downloads.iter().any(|d| d == spec.id),
                    file_path: path.to_string_lossy().into_owned(),
                    installed_bytes,
                    partial_bytes,
                    experimental_kernel_note: spec.experimental_kernel_note.map(str::to_string),
                }
            })
            .collect();

        // Include any user-provided custom *.gguf dropped into AppLocalData/models.
        if let Ok(entries) = fs::read_dir(&self.models_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if !name.to_ascii_lowercase().ends_with(".gguf") {
                    continue;
                }
                if list
                    .iter()
                    .any(|item| item.filename.eq_ignore_ascii_case(name))
                {
                    continue;
                }
                let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                list.push(HyMt2ModelState {
                    id: name.to_string(),
                    display_name: format!("사용자 로컬 모델 ({name})"),
                    tier: "custom".to_string(),
                    repo: "local".to_string(),
                    filename: name.to_string(),
                    download_url: String::new(),
                    expected_bytes: size,
                    sha256: String::new(),
                    description: "AppLocalData models 폴더에 직접 추가된 GGUF 모델".to_string(),
                    min_ram_mb: 2_000,
                    min_vram_mb: 0,
                    recommended: false,
                    installed: true,
                    loaded: loaded_id.as_deref() == Some(name),
                    downloading: false,
                    file_path: path.to_string_lossy().into_owned(),
                    installed_bytes: size,
                    partial_bytes: 0,
                    experimental_kernel_note: None,
                });
            }
        }
        list
    }

    pub async fn available_provider_models(&self) -> Vec<ModelInfo> {
        let models = self.list_models().await;
        let mut installed_first: Vec<ModelInfo> = Vec::new();
        let mut remote_rest: Vec<ModelInfo> = Vec::new();
        for m in models {
            let suffix = if m.loaded {
                " · 메모리 로드됨"
            } else if m.installed {
                " · 설치됨"
            } else if m.recommended {
                " · 권장(다운로드 필요)"
            } else {
                " · 미설치"
            };
            let info = ModelInfo {
                name: m.id,
                display_name: format!("{}{}", m.display_name, suffix),
            };
            if m.installed {
                installed_first.push(info);
            } else {
                remote_rest.push(info);
            }
        }
        installed_first.extend(remote_rest);
        installed_first
    }

    pub fn resolve_model_path(&self, requested: &str) -> Result<(String, PathBuf), String> {
        let trimmed = requested.trim();
        if !trimmed.is_empty() {
            let explicit = PathBuf::from(trimmed);
            if explicit.is_file()
                && explicit
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"))
            {
                let id = explicit
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(trimmed)
                    .to_string();
                return Ok((id, explicit));
            }
            if let Some(spec) = find_spec(trimmed) {
                let candidate = self.models_dir.join(spec.filename);
                if candidate.is_file() {
                    return Ok((spec.id.to_string(), candidate));
                }
                return Err(format!(
                    "Hy-MT2 모델({})이 아직 다운로드되지 않았습니다. 설정 → AI 및 모델에서 다운로드하세요.",
                    spec.filename
                ));
            }
            let safe_name = Path::new(trimmed)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(trimmed);
            let candidate = self.models_dir.join(safe_name);
            if candidate.is_file() {
                return Ok((safe_name.to_string(), candidate));
            }
        }

        // Fall back cleanly to any installed model ordered by hardware recommendation, then size.
        let hw = self.detect_hardware_cached();
        let priority = [
            hw.recommended_model_id.as_str(),
            "Hy-MT2-1.8B-Q4_K_M.gguf",
            "Hy-MT2-1.8B-Q6_K.gguf",
            "Hy-MT2-7B-Q4_K_M.gguf",
            "Hy-MT2-1.8B-2Bit.gguf",
            "Hy-MT2-1.8B-1.25Bit.gguf",
        ];
        for id in priority {
            let candidate = self.models_dir.join(id);
            if candidate.is_file() {
                return Ok((id.to_string(), candidate));
            }
        }
        if let Ok(entries) = fs::read_dir(&self.models_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file()
                    && path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("gguf"))
                {
                    let name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("custom.gguf")
                        .to_string();
                    return Ok((name, path));
                }
            }
        }
        Err(format!(
            "설치된 Hy-MT2 GGUF 모델이 없습니다({}). 설정 → AI 및 모델에서 모델을 다운로드하세요.",
            self.models_dir.display()
        ))
    }

    pub async fn download_model(
        &self,
        model_id: &str,
        mut on_progress: impl FnMut(ModelDownloadProgress) + Send,
    ) -> Result<HyMt2ModelState, String> {
        let spec = find_spec(model_id)
            .ok_or_else(|| format!("알 수 없는 Hy-MT2 모델 ID입니다: {model_id}"))?;
        let final_path = self.models_dir.join(spec.filename);
        let part_path = partial_model_path(&final_path);
        fs::create_dir_all(&self.models_dir)
            .map_err(|e| format!("모델 폴더를 만들지 못했습니다: {e}"))?;

        if final_path.is_file() {
            on_progress(ModelDownloadProgress {
                model_id: spec.id.to_string(),
                status: "verifying".into(),
                downloaded_bytes: spec.expected_bytes,
                total_bytes: spec.expected_bytes,
                percent: 100.0,
                speed_mbps: 0.0,
                message: Some("기존 모델 무결성 검증 중…".into()),
            });
            let valid_existing = if spec.sha256.is_empty() {
                fs::metadata(&final_path)
                    .map(|m| m.len() >= 1_048_576)
                    .unwrap_or(false)
            } else {
                let path_clone = final_path.clone();
                let existing_sha = tokio::task::spawn_blocking(move || sha256_file(&path_clone))
                    .await
                    .map_err(|e| format!("SHA256 검사 작업 오류: {e}"))??;
                existing_sha.eq_ignore_ascii_case(spec.sha256)
            };
            if valid_existing {
                on_progress(ModelDownloadProgress {
                    model_id: spec.id.to_string(),
                    status: "completed".into(),
                    downloaded_bytes: spec.expected_bytes,
                    total_bytes: spec.expected_bytes,
                    percent: 100.0,
                    speed_mbps: 0.0,
                    message: Some("이미 설치 및 검증 완료".into()),
                });
                return self
                    .list_models()
                    .await
                    .into_iter()
                    .find(|m| m.id == spec.id)
                    .ok_or_else(|| "모델 상태를 조회하지 못했습니다.".to_string());
            }
            let _ = fs::remove_file(&final_path);
        }

        let token = CancellationToken::new();
        {
            let mut cancels = self.download_cancels.lock().await;
            if cancels.contains_key(spec.id) {
                return Err("해당 모델이 이미 다운로드 중입니다.".into());
            }
            cancels.insert(spec.id.to_string(), token.clone());
        }

        struct DownloadCleanup<'a> {
            cancels: &'a Mutex<HashMap<String, CancellationToken>>,
            id: String,
        }
        impl Drop for DownloadCleanup<'_> {
            fn drop(&mut self) {
                if let Ok(mut guard) = self.cancels.try_lock() {
                    guard.remove(&self.id);
                }
            }
        }
        let _cleanup = DownloadCleanup {
            cancels: &self.download_cancels,
            id: spec.id.to_string(),
        };

        let mut existing_len = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
        if existing_len > spec.expected_bytes {
            let _ = fs::remove_file(&part_path);
            existing_len = 0;
        }

        let download_client = reqwest::Client::builder()
            .user_agent("Fluo-HyMT2/0.1")
            .redirect(reqwest::redirect::Policy::limited(8))
            .build()
            .map_err(|e| format!("다운로드 클라이언트를 초기화하지 못했습니다: {e}"))?;
        let url = hf_download_url(spec.repo, spec.filename);
        let mut req = download_client.get(&url);
        if existing_len > 0 {
            req = req.header(reqwest::header::RANGE, format!("bytes={existing_len}-"));
        }

        let response = tokio::select! {
            res = req.send() => res.map_err(|e| format!("모델 다운로드 요청 실패: {e}"))?,
            _ = token.cancelled() => {
                on_progress(ModelDownloadProgress {
                    model_id: spec.id.to_string(),
                    status: "cancelled".into(),
                    downloaded_bytes: existing_len,
                    total_bytes: spec.expected_bytes,
                    percent: percent_of(existing_len, spec.expected_bytes),
                    speed_mbps: 0.0,
                    message: Some("다운로드가 취소되었습니다(이어받기 가능).".into()),
                });
                return Err("다운로드가 취소되었습니다.".into());
            }
        };

        let status = response.status();
        let append_mode = status == reqwest::StatusCode::PARTIAL_CONTENT && existing_len > 0;
        if !status.is_success() {
            // Range unsatisfactory when part already equals total size: try fresh/verify.
            if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE
                && existing_len == spec.expected_bytes
            {
                // Fall through to verify directly
                existing_len = spec.expected_bytes;
            } else {
                return Err(format!("모델 서버 응답 오류 (HTTP {status})"));
            }
        }

        if existing_len < spec.expected_bytes || !append_mode {
            let total_bytes = if append_mode {
                response
                    .content_length()
                    .map(|rem| existing_len + rem)
                    .unwrap_or(spec.expected_bytes)
            } else {
                response.content_length().unwrap_or(spec.expected_bytes)
            };
            let mut downloaded = if append_mode { existing_len } else { 0 };
            let file = if append_mode {
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&part_path)
            } else {
                File::create(&part_path)
            }
            .map_err(|e| format!("임시 모델 파일을 열지 못했습니다: {e}"))?;
            let mut writer = BufWriter::with_capacity(256 * 1024, file);

            let start_bytes = downloaded;
            let start_time = Instant::now();
            let mut last_emit = Instant::now();
            let mut stream = response.bytes_stream();

            loop {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        let _ = writer.flush();
                        on_progress(ModelDownloadProgress {
                            model_id: spec.id.to_string(),
                            status: "cancelled".into(),
                            downloaded_bytes: downloaded,
                            total_bytes,
                            percent: percent_of(downloaded, total_bytes),
                            speed_mbps: 0.0,
                            message: Some("다운로드가 일시중지/취소되었습니다(이어받기 가능).".into()),
                        });
                        return Err("모델 다운로드가 취소되었습니다.".into());
                    }
                    chunk = stream.next() => {
                        match chunk {
                            Some(Ok(bytes)) => {
                                writer
                                    .write_all(&bytes)
                                    .map_err(|e| format!("모델 파일 쓰기 오류: {e}"))?;
                                downloaded += bytes.len() as u64;
                                if last_emit.elapsed() >= Duration::from_millis(160) || downloaded >= total_bytes {
                                    let secs = start_time.elapsed().as_secs_f64().max(0.05);
                                    let speed_mbps = (downloaded.saturating_sub(start_bytes) as f64) / (1024.0 * 1024.0) / secs;
                                    on_progress(ModelDownloadProgress {
                                        model_id: spec.id.to_string(),
                                        status: "downloading".into(),
                                        downloaded_bytes: downloaded,
                                        total_bytes,
                                        percent: percent_of(downloaded, total_bytes),
                                        speed_mbps,
                                        message: None,
                                    });
                                    last_emit = Instant::now();
                                }
                            }
                            Some(Err(e)) => {
                                let _ = writer.flush();
                                return Err(format!("다운로드 스트림 오류: {e}"));
                            }
                            None => break,
                        }
                    }
                }
            }
            writer
                .flush()
                .map_err(|e| format!("모델 파일 플러시 오류: {e}"))?;
        }

        on_progress(ModelDownloadProgress {
            model_id: spec.id.to_string(),
            status: "verifying".into(),
            downloaded_bytes: spec.expected_bytes,
            total_bytes: spec.expected_bytes,
            percent: 100.0,
            speed_mbps: 0.0,
            message: Some("SHA256 무결성 검사 중…".into()),
        });

        if !spec.sha256.is_empty() {
            let part_clone = part_path.clone();
            let actual_sha = tokio::task::spawn_blocking(move || sha256_file(&part_clone))
                .await
                .map_err(|e| format!("SHA256 검사 실패: {e}"))??;
            if !actual_sha.eq_ignore_ascii_case(spec.sha256) {
                let _ = fs::remove_file(&part_path);
                return Err(format!(
                    "다운로드한 모델 파일의 SHA256 체크섬이 일치하지 않습니다(예상: {}, 실제: {}).",
                    spec.sha256, actual_sha
                ));
            }
        } else {
            let downloaded_len = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
            if downloaded_len < 1_048_576 {
                let _ = fs::remove_file(&part_path);
                return Err("다운로드한 모델 파일 크기가 비정상적으로 작습니다.".into());
            }
        }

        if final_path.exists() {
            let _ = fs::remove_file(&final_path);
        }
        fs::rename(&part_path, &final_path)
            .map_err(|e| format!("다운로드한 모델을 최종 위치로 이동하지 못했습니다: {e}"))?;

        on_progress(ModelDownloadProgress {
            model_id: spec.id.to_string(),
            status: "completed".into(),
            downloaded_bytes: spec.expected_bytes,
            total_bytes: spec.expected_bytes,
            percent: 100.0,
            speed_mbps: 0.0,
            message: Some("모델 다운로드 및 검증 완료".into()),
        });

        self.list_models()
            .await
            .into_iter()
            .find(|m| m.id == spec.id)
            .ok_or_else(|| "완료된 모델을 찾지 못했습니다.".to_string())
    }

    pub async fn cancel_download(&self, model_id: &str) -> bool {
        let guard = self.download_cancels.lock().await;
        if let Some(token) = guard.get(model_id) {
            token.cancel();
            true
        } else {
            false
        }
    }

    pub async fn delete_model(&self, model_id: &str) -> Result<(), String> {
        let _ = self.cancel_download(model_id).await;
        let is_currently_loaded = self
            .loaded_meta
            .read()
            .ok()
            .and_then(|guard| guard.as_ref().map(|m| m.model_id == model_id))
            .unwrap_or(false);
        if is_currently_loaded {
            let _ = self.unload().await;
        }
        let file_name = find_spec(model_id)
            .map(|s| s.filename.to_string())
            .or_else(|| {
                Path::new(model_id)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
            })
            .ok_or_else(|| "올바른 모델 이름이 아닙니다.".to_string())?;
        let target = self.models_dir.join(&file_name);
        let part = partial_model_path(&target);
        if part.exists() {
            let _ = fs::remove_file(&part);
        }
        if target.exists() {
            fs::remove_file(&target)
                .map_err(|e| format!("모델 파일을 삭제하지 못했습니다: {e}"))?;
        }
        Ok(())
    }

    fn resolve_worker_model_spec(&self, settings: &AppSettings) -> Result<WorkerModelSpec, String> {
        let (model_id, file_path) = self.resolve_model_path(&settings.model)?;
        let hw = self.detect_hardware_cached();
        let file_size_bytes = fs::metadata(&file_path).map(|m| m.len()).unwrap_or(0);
        let (desired_gpu_layers, hw_backend) =
            resolve_optimal_gpu_layers(settings, hw, file_size_bytes);
        let ctx_size = settings.hy_mt2_ctx_size.clamp(2048, 32768);
        let threads = if settings.hy_mt2_threads > 0 {
            settings.hy_mt2_threads as i32
        } else {
            default_cpu_threads()
        };
        Ok(WorkerModelSpec {
            model_id,
            file_path,
            n_gpu_layers: desired_gpu_layers,
            preferred_device_index: (desired_gpu_layers > 0)
                .then_some(hw.selected_gpu_device_index)
                .flatten(),
            backend_label: hw_backend,
            ctx_size,
            threads,
        })
    }

    pub async fn test_model_load(
        &self,
        settings: &AppSettings,
    ) -> Result<(String, String), String> {
        let spec = self.resolve_worker_model_spec(settings)?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.send_worker_command(WorkerCommand::EnsureLoaded {
            spec,
            reply: reply_tx,
        })?;
        let meta = reply_rx
            .await
            .map_err(|_| "Hy-MT2 모델 로드 응답을 받지 못했습니다.".to_string())??;
        self.touch_activity();
        Ok((meta.model_id, meta.backend_label))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn translate_segments(
        &self,
        settings: &AppSettings,
        segments: &[SegmentInput],
        context: &PromptContext<'_>,
        page_url: Option<&str>,
        prior_context: &[ContextPair],
        force: bool,
        cancel: CancellationToken,
        mut on_segment: impl FnMut(SegmentResult) + Send,
    ) -> Result<(Vec<SegmentResult>, String, String), String> {
        if segments.is_empty() {
            return Ok((Vec::new(), String::new(), "idle".into()));
        }
        self.active_inference_jobs.fetch_add(1, Ordering::AcqRel);
        struct ActiveGuard(Arc<AtomicUsize>, Arc<AtomicU64>);
        impl Drop for ActiveGuard {
            fn drop(&mut self) {
                self.1.store(now_epoch_ms(), Ordering::Relaxed);
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        let _active_guard = ActiveGuard(
            Arc::clone(&self.active_inference_jobs),
            Arc::clone(&self.last_activity_ms),
        );

        let spec = self.resolve_worker_model_spec(settings)?;
        let model_id = spec.model_id.clone();
        let fallback_backend_label = spec.backend_label.clone();

        let target_lang = context.target_language.to_string();
        let style = context.style.to_string();
        let page_title = context.project_name.and_then(sanitize_page_title_context);
        let glossary = context.glossary.to_vec();
        let page_key = page_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        if force && let Some(ref key) = page_key {
            self.clear_page_history(Some(key)).await;
        }

        let mut initial_history = if let Some(ref key) = page_key {
            self.page_histories
                .lock()
                .await
                .get(key)
                .cloned()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        merge_context_pairs(&mut initial_history, prior_context);

        let index_by_id: HashMap<String, usize> = segments
            .iter()
            .enumerate()
            .map(|(i, s)| (s.id.clone(), i))
            .collect();
        let inputs_owned = segments.to_vec();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SegmentResult>();
        let (reply_tx, mut reply_rx) =
            tokio::sync::oneshot::channel::<Result<Vec<ContextPair>, String>>();

        self.send_worker_command(WorkerCommand::TranslateBatch {
            spec,
            segments: inputs_owned,
            target_lang,
            style,
            page_title,
            glossary,
            history: initial_history,
            cancel,
            progress_tx: tx,
            reply: reply_tx,
        })?;

        let mut results = Vec::with_capacity(segments.len());
        let mut updated_history: Option<Vec<ContextPair>> = None;
        let mut worker_finished = false;
        loop {
            tokio::select! {
                maybe_seg = rx.recv() => {
                    if let Some(seg) = maybe_seg {
                        on_segment(seg.clone());
                        results.push(seg);
                    } else {
                        break;
                    }
                }
                res = &mut reply_rx => {
                    worker_finished = true;
                    while let Ok(seg) = rx.try_recv() {
                        on_segment(seg.clone());
                        results.push(seg);
                    }
                    let hist_outcome = res.map_err(|_| "Hy-MT2 추론 워커가 종료되었습니다.".to_string())??;
                    updated_history = Some(hist_outcome);
                    break;
                }
            }
        }
        if !worker_finished {
            let hist_outcome = reply_rx
                .await
                .map_err(|_| "Hy-MT2 추론 워커가 종료되었습니다.".to_string())??;
            updated_history = Some(hist_outcome);
        }
        results.sort_by_key(|r| index_by_id.get(&r.id).copied().unwrap_or(usize::MAX));
        if let (Some(key), Some(next_hist)) = (page_key, updated_history) {
            self.store_page_history(key, next_hist).await;
        }
        self.touch_activity();
        let actual_backend = self
            .loaded_model_info()
            .await
            .map(|(_, b)| b)
            .unwrap_or(fallback_backend_label);
        Ok((results, model_id, actual_backend))
    }

    async fn store_page_history(&self, page_key: String, mut history: Vec<ContextPair>) {
        // Keep only entries with an actual translation so subsequent chunks inherit clean pairs.
        history.retain(|pair| {
            pair.translation
                .as_deref()
                .is_some_and(|t| !t.trim().is_empty())
        });
        const MAX_PAGE_HISTORY: usize = 240;
        if history.len() > MAX_PAGE_HISTORY {
            history.drain(..history.len() - MAX_PAGE_HISTORY);
        }
        let mut histories = self.page_histories.lock().await;
        histories.insert(page_key.clone(), history);
        let mut order = self.page_history_order.lock().await;
        order.retain(|existing| existing != &page_key);
        order.push(page_key);
        const MAX_TRACKED_PAGES: usize = 8;
        while order.len() > MAX_TRACKED_PAGES {
            let evicted = order.remove(0);
            histories.remove(&evicted);
        }
    }
}

impl Drop for HyMt2Engine {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.worker_tx.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.send(WorkerCommand::Shutdown);
        }
    }
}

fn run_hy_mt2_worker(
    rx: std_mpsc::Receiver<WorkerCommand>,
    backend: Arc<LlamaBackend>,
    loaded_meta: Arc<StdRwLock<Option<LoadedModelMeta>>>,
) {
    let mut pending_cmd: Option<WorkerCommand> = None;

    'model_loop: loop {
        let cmd = match pending_cmd.take() {
            Some(c) => c,
            None => match rx.recv() {
                Ok(c) => c,
                Err(_) => break 'model_loop,
            },
        };

        let spec = match cmd.spec() {
            Some(spec) => spec.clone(),
            None => match cmd {
                WorkerCommand::Unload { reply } => {
                    if let Ok(mut guard) = loaded_meta.write() {
                        *guard = None;
                    }
                    let _ = reply.send(false);
                    continue 'model_loop;
                }
                WorkerCommand::Shutdown => break 'model_loop,
                _ => continue 'model_loop,
            },
        };

        if let Ok(mut guard) = loaded_meta.write() {
            *guard = None;
        }

        let mut attempts: Vec<(u32, Option<usize>, String)> = Vec::new();
        attempts.push((
            spec.n_gpu_layers,
            spec.preferred_device_index,
            spec.backend_label.clone(),
        ));
        if spec.n_gpu_layers > 16 {
            let half_ngl = 12u32.max(spec.n_gpu_layers.min(32) / 2);
            attempts.push((
                half_ngl,
                spec.preferred_device_index,
                format!("{}-fallback-hybrid", spec.backend_label),
            ));
        }
        if spec.n_gpu_layers > 0 {
            attempts.push((0, None, "cpu(fallback)".to_string()));
        }

        let mut last_load_err = String::new();
        let mut active_cmd_slot = Some(cmd);

        'attempt_loop: for (attempt_ngl, pin_dev, attempt_label) in attempts {
            let mut model_params = LlamaModelParams::default().with_n_gpu_layers(attempt_ngl);
            if attempt_ngl > 0 {
                model_params = model_params.with_split_mode(LlamaSplitMode::None);
                if let Some(dev_idx) = pin_dev
                    && let Ok(pinned) = LlamaModelParams::default()
                        .with_n_gpu_layers(attempt_ngl)
                        .with_split_mode(LlamaSplitMode::None)
                        .with_devices(&[dev_idx])
                {
                    model_params = pinned;
                }
            }

            let model = match LlamaModel::load_from_file(&backend, &spec.file_path, &model_params) {
                Ok(m) => m,
                Err(error) => {
                    last_load_err = format!(
                        "Hy-MT2 모델({})을 로드하지 못했습니다: {error}",
                        spec.file_path.display()
                    );
                    continue 'attempt_loop;
                }
            };
            let detected = ModelFamily::detect(&model, &spec.model_id);
            let family = match find_spec(&spec.model_id) {
                Some(entry)
                    if detected == ModelFamily::HyMt2 && entry.family != ModelFamily::HyMt2 =>
                {
                    entry.family
                }
                _ => detected,
            };
            let mut session = match HyMt2Session::new(
                &backend,
                &model,
                family,
                spec.ctx_size,
                spec.threads,
                attempt_ngl,
            ) {
                Ok(s) => s,
                Err(err) => {
                    last_load_err = err;
                    continue 'attempt_loop;
                }
            };

            let mut active_cmd = active_cmd_slot
                .take()
                .expect("worker command must still be unconsumed on model load");
            let chat_template = model.chat_template(None).ok();
            let uses_hy_template = family.is_hy_family();

            let active_meta = LoadedModelMeta {
                model_id: spec.model_id.clone(),
                backend_label: attempt_label,
            };
            if let Ok(mut guard) = loaded_meta.write() {
                *guard = Some(active_meta.clone());
            }

            loop {
                match active_cmd {
                    WorkerCommand::EnsureLoaded {
                        spec: req_spec,
                        reply,
                    } => {
                        if req_spec.model_id != spec.model_id
                            || req_spec.file_path != spec.file_path
                            || req_spec.n_gpu_layers != spec.n_gpu_layers
                            || req_spec.preferred_device_index != spec.preferred_device_index
                        {
                            pending_cmd = Some(WorkerCommand::EnsureLoaded {
                                spec: req_spec,
                                reply,
                            });
                            break 'attempt_loop;
                        }
                        let _ = reply.send(Ok(active_meta.clone()));
                    }
                    WorkerCommand::TranslateBatch {
                        spec: req_spec,
                        segments,
                        target_lang,
                        style,
                        page_title,
                        glossary,
                        history,
                        cancel,
                        progress_tx,
                        reply,
                    } => {
                        if req_spec.model_id != spec.model_id
                            || req_spec.file_path != spec.file_path
                            || req_spec.n_gpu_layers != spec.n_gpu_layers
                            || req_spec.preferred_device_index != spec.preferred_device_index
                        {
                            pending_cmd = Some(WorkerCommand::TranslateBatch {
                                spec: req_spec,
                                segments,
                                target_lang,
                                style,
                                page_title,
                                glossary,
                                history,
                                cancel,
                                progress_tx,
                                reply,
                            });
                            break 'attempt_loop;
                        }
                        if session.threads != req_spec.threads
                            && let Err(err) = session.rebuild_threads(req_spec.threads)
                        {
                            let _ = reply.send(Err(err));
                            break 'attempt_loop;
                        }
                        let outcome = process_worker_translation_batch(
                            &mut session,
                            &model,
                            uses_hy_template,
                            chat_template.as_ref(),
                            &segments,
                            &target_lang,
                            &style,
                            page_title.as_deref(),
                            &glossary,
                            history,
                            req_spec.ctx_size,
                            &cancel,
                            &progress_tx,
                        );
                        let _ = reply.send(outcome);
                    }
                    WorkerCommand::Unload { reply } => {
                        if let Ok(mut guard) = loaded_meta.write() {
                            *guard = None;
                        }
                        drop(session);
                        drop(model);
                        let _ = reply.send(true);
                        continue 'model_loop;
                    }
                    WorkerCommand::Shutdown => {
                        if let Ok(mut guard) = loaded_meta.write() {
                            *guard = None;
                        }
                        drop(session);
                        drop(model);
                        break 'model_loop;
                    }
                }

                active_cmd = match rx.recv() {
                    Ok(c) => c,
                    Err(_) => {
                        if let Ok(mut guard) = loaded_meta.write() {
                            *guard = None;
                        }
                        break 'model_loop;
                    }
                };
            }
        }

        if let Some(failed_cmd) = active_cmd_slot.take() {
            failed_cmd.fail_load(last_load_err);
            continue 'model_loop;
        }

        if let Ok(mut guard) = loaded_meta.write() {
            *guard = None;
        }
    }
}

struct HyMt2Session<'a> {
    backend: &'a LlamaBackend,
    model: &'a LlamaModel,
    family: ModelFamily,
    ctx: llama_cpp_2::context::LlamaContext<'a>,
    current_n_ctx: u32,
    n_seq_max: u32,
    threads: i32,
    cached_seq0_tokens: Vec<llama_cpp_2::token::LlamaToken>,
}

impl<'a> HyMt2Session<'a> {
    fn new(
        backend: &'a LlamaBackend,
        model: &'a LlamaModel,
        family: ModelFamily,
        max_ctx_size: u32,
        threads: i32,
        n_gpu_layers: u32,
    ) -> Result<Self, String> {
        let caps = family.capabilities();
        // Reserve slot `8` on GPU for shared instruction KV prefix copy (`0..8` = 8 active slots);
        // step down KV slot count gracefully on tight-VRAM (2-3 GB) GPUs before failing.
        let attempts: Vec<(u32, u32)> = if caps.prefer_clean_context_per_request {
            vec![(max_ctx_size.clamp(1536, 2048), 1)]
        } else if n_gpu_layers > 0 {
            vec![
                (max_ctx_size.clamp(2048, 2560), 9),
                (max_ctx_size.clamp(1536, 2048), 3),
                (max_ctx_size.clamp(1024, 1536), 1),
            ]
        } else {
            vec![(max_ctx_size.clamp(1536, 2048), 1)]
        };
        let mut last_err = String::new();
        for (initial_ctx, n_seq_max) in attempts {
            match build_llama_context(backend, model, family, initial_ctx, n_seq_max, threads) {
                Ok(ctx) => {
                    return Ok(Self {
                        backend,
                        model,
                        family,
                        ctx,
                        current_n_ctx: initial_ctx,
                        n_seq_max,
                        threads,
                        cached_seq0_tokens: Vec::new(),
                    });
                }
                Err(err) => {
                    last_err = err;
                }
            }
        }
        Err(last_err)
    }

    fn rebuild_threads(&mut self, threads: i32) -> Result<(), String> {
        self.ctx = build_llama_context(
            self.backend,
            self.model,
            self.family,
            self.current_n_ctx,
            self.n_seq_max,
            threads,
        )?;
        self.threads = threads;
        self.cached_seq0_tokens.clear();
        Ok(())
    }

    fn clear_all_kv(&mut self) {
        self.ctx.clear_kv_cache();
        self.cached_seq0_tokens.clear();
    }

    fn ensure_capacity(&mut self, needed_tokens: u32, max_ctx_size: u32) -> Result<(), String> {
        let clamped_need = needed_tokens.min(max_ctx_size).max(1024);
        if clamped_need <= self.current_n_ctx {
            return Ok(());
        }
        let grown = (clamped_need + 256).min(max_ctx_size).max(clamped_need);
        self.ctx = build_llama_context(
            self.backend,
            self.model,
            self.family,
            grown,
            self.n_seq_max,
            self.threads,
        )?;
        self.current_n_ctx = grown;
        self.cached_seq0_tokens.clear();
        Ok(())
    }
}

fn build_llama_context<'a>(
    backend: &'a LlamaBackend,
    model: &'a LlamaModel,
    family: ModelFamily,
    ctx_tokens: u32,
    n_seq_max: u32,
    threads: i32,
) -> Result<llama_cpp_2::context::LlamaContext<'a>, String> {
    let caps = family.capabilities();
    let n_ctx = NonZeroU32::new(ctx_tokens.max(512));
    let batch_threads = default_batch_threads(threads);
    // Keep unified KV cache with 512 batch/ubatch and F16 KV as safe PC default;
    // hybrid DeltaNet models (Qwen 3.5) explicitly remain on F16 KV (`supports_kv_q8 = false`).
    let mut ctx_params = LlamaContextParams::default()
        .with_n_ctx(n_ctx)
        .with_n_batch(512)
        .with_n_ubatch(512)
        .with_n_seq_max(if caps.prefer_clean_context_per_request {
            1
        } else {
            n_seq_max.max(1)
        })
        .with_kv_unified(true)
        .with_no_perf(true)
        .with_n_threads(threads)
        .with_n_threads_batch(batch_threads);
    if !caps.supports_kv_q8 {
        ctx_params = ctx_params
            .with_type_k(llama_cpp_2::context::params::KvCacheType::F16)
            .with_type_v(llama_cpp_2::context::params::KvCacheType::F16);
    }
    let _ = caps.supports_flash_attn;
    model
        .new_context(backend, ctx_params)
        .map_err(|e| format!("온디바이스 추론 컨텍스트를 만들지 못했습니다: {e}"))
}

#[inline]
fn shortcut_translation(source_text: &str, target_language: &str) -> Option<String> {
    if source_text.trim().is_empty() {
        return Some(source_text.to_string());
    }
    if let Some(silent) = silent_ellipsis_shortcut(source_text) {
        return Some(silent);
    }
    if let Some(passthrough) = non_translatable_shortcut(source_text) {
        return Some(passthrough);
    }
    if let Some(native) = already_in_target_language_shortcut(source_text, target_language) {
        return Some(native);
    }
    None
}

fn is_dialogue_line(line: &str, is_cjk: bool) -> bool {
    let l = line.trim();
    if l.is_empty() {
        return false;
    }
    const QUOTE_PAIRS: [(char, char); 6] = [
        ('「', '」'),
        ('『', '』'),
        ('“', '”'),
        ('"', '"'),
        ('〝', '〟'),
        ('（', '）'),
    ];
    let stripped = l.trim_end_matches([' ', '\t']);
    if QUOTE_PAIRS
        .iter()
        .any(|&(open, close)| stripped.starts_with(open) && stripped.ends_with(close))
        || (is_cjk && stripped.starts_with('(') && stripped.ends_with(')'))
    {
        return true;
    }
    stripped.starts_with('「')
        || stripped.starts_with('“')
        || stripped.starts_with("— ")
        || stripped.starts_with("― ")
}

fn split_list_bullet_prefix(line: &str) -> Option<(&str, &str)> {
    let trimmed_start = line.trim_start();
    let indent_len = line.len() - trimmed_start.len();
    for bullet in ["- ", "* ", "• ", "· ", "・ ", "・"] {
        if let Some(body) = trimmed_start.strip_prefix(bullet) {
            let body_trim = body.trim();
            if !body_trim.is_empty()
                && !body_trim
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit())
            {
                let prefix_len = indent_len + bullet.len();
                return Some((&line[..prefix_len], body_trim));
            }
        }
    }
    None
}

fn split_changelog_scope_prefix(body: &str) -> Option<(&str, &str)> {
    let check_scope = |scope: &str| -> bool {
        if scope.is_empty() || !scope.starts_with(|c: char| c.is_ascii_lowercase()) {
            return false;
        }
        let is_plain_scope = scope.len() <= 20
            && scope
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '/'));
        let is_conventional_scope = if let Some((ty, inner_rest)) = scope.split_once('(') {
            if let Some(inner) = inner_rest.strip_suffix(')') {
                ty.len() >= 2
                    && ty.len() <= 12
                    && ty.chars().all(|c| c.is_ascii_lowercase())
                    && !inner.is_empty()
                    && inner.len() <= 24
                    && inner.chars().all(|c| {
                        c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/')
                    })
            } else {
                false
            }
        } else {
            false
        };
        is_plain_scope || is_conventional_scope
    };
    if let Some(after_stars) = body.strip_prefix("**")
        && let Some(colon_idx) = after_stars.find(":**")
        && colon_idx > 0
        && colon_idx <= 30
    {
        let scope = &after_stars[..colon_idx];
        let after_bold = &after_stars[colon_idx + ":**".len()..];
        if after_bold.starts_with(' ') && check_scope(scope) {
            let rest = after_bold.trim_start_matches(' ');
            if !rest.is_empty() {
                let prefix_len = body.len() - rest.len();
                return Some((&body[..prefix_len], rest));
            }
        }
    }
    let colon_idx = body.find(':')?;
    if colon_idx == 0 || colon_idx > 30 {
        return None;
    }
    let scope = &body[..colon_idx];
    let after_colon = &body[colon_idx + 1..];
    if !after_colon.starts_with(' ') {
        return None;
    }
    let rest = after_colon.trim_start_matches(' ');
    if rest.is_empty() {
        return None;
    }
    if check_scope(scope) {
        let prefix_len = body.len() - rest.len();
        Some((&body[..prefix_len], rest))
    } else {
        None
    }
}

fn has_structured_multiline_entries(text: &str) -> bool {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < 2 {
        return false;
    }
    let bullet_count = lines
        .iter()
        .filter(|l| split_list_bullet_prefix(l).is_some())
        .count();
    if bullet_count >= 2 {
        return true;
    }
    if lines.len() <= 2 || text.chars().count() <= 160 {
        return false;
    }
    let has_soft_wrap = lines.windows(2).any(|w| {
        let prev = w[0];
        let next = w[1];
        let prev_is_heading = prev.chars().count() <= 36;
        let prev_is_structured = prev.contains(';')
            || prev.ends_with(['.', '!', '?', ':', ';', '。', '！', '？', '」', '』', '”', '"', ')', ']']);
        let next_is_list = split_list_bullet_prefix(next).is_some();
        let next_starts_mid_phrase = next
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_uppercase());
        !prev_is_heading && !prev_is_structured && !next_is_list && next_starts_mid_phrase
    });
    if has_soft_wrap {
        return false;
    }
    let is_cjk = has_cjk_or_kana(text);
    let structured_count = lines
        .iter()
        .filter(|l| {
            is_dialogue_line(l, is_cjk)
                || l.contains(';')
                || l.ends_with(['.', '!', '?', ':', ';', '。', '！', '？', '」', '』', '”', '"'])
                || l.chars().count() <= 36
        })
        .count();
    structured_count * 2 >= lines.len()
}

fn has_mixed_dialogue_and_narration(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let is_cjk = has_cjk_or_kana(trimmed);
    let lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < 2 {
        return false;
    }
    let mut has_dlg = false;
    let mut has_nar = false;
    for l in lines {
        if is_dialogue_line(l, is_cjk) {
            has_dlg = true;
        } else {
            has_nar = true;
        }
        if has_dlg && has_nar {
            return true;
        }
    }
    false
}

fn segment_needs_line_split(source_text: &str) -> bool {
    has_structured_multiline_entries(source_text) || has_mixed_dialogue_and_narration(source_text)
}

fn is_parallel_gpu_candidate(source_text: &str) -> bool {
    let chars = source_text.chars().count();
    chars <= 2400 && !segment_needs_line_split(source_text) && !is_dialogue_segment(source_text)
}

fn is_western_abbreviation_before_dot(chars: &[(usize, char)], dot_idx: usize) -> bool {
    if dot_idx == 0 {
        return false;
    }
    if dot_idx + 1 < chars.len()
        && chars[dot_idx - 1].1.is_ascii_digit()
        && chars[dot_idx + 1].1.is_ascii_digit()
    {
        return true;
    }
    let mut k = dot_idx;
    while k > 0 && chars[k - 1].1.is_ascii_alphanumeric() {
        k -= 1;
    }
    let word: String = chars[k..dot_idx].iter().map(|(_, c)| *c).collect();
    if word.is_empty() {
        return false;
    }
    if word.len() == 1 && word.chars().all(|c| c.is_ascii_alphabetic()) {
        return true;
    }
    matches!(
        word.to_ascii_lowercase().as_str(),
        "mr" | "mrs"
            | "ms"
            | "dr"
            | "prof"
            | "sr"
            | "jr"
            | "st"
            | "vs"
            | "etc"
            | "e.g"
            | "i.e"
            | "no"
            | "inc"
            | "ltd"
            | "corp"
            | "vol"
            | "ch"
            | "fig"
            | "al"
            | "jan"
            | "feb"
            | "mar"
            | "apr"
            | "aug"
            | "sep"
            | "sept"
            | "oct"
            | "nov"
            | "dec"
    )
}

fn split_paragraph_sentences_inner(
    text: &str,
    min_chars: usize,
    merge_short_tail: bool,
) -> Option<Vec<String>> {
    if text.chars().count() <= min_chars || text.contains('\n') || is_dialogue_segment(text) {
        return None;
    }
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let track_ascii_quotes = text.chars().filter(|&c| c == '"').count() % 2 == 0;
    let mut bracket_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut in_ascii_quote = false;
    let mut cjk_quote_depth = 0usize;
    let mut raw_sentences: Vec<String> = Vec::new();
    let mut sent_start_byte = 0usize;
    let mut i = 0usize;

    while i < chars.len() {
        let (_, ch) = chars[i];
        match ch {
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.saturating_sub(1),
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            '"' if track_ascii_quotes => in_ascii_quote = !in_ascii_quote,
            '“' | '「' | '『' => cjk_quote_depth += 1,
            '”' | '」' | '』' => cjk_quote_depth = cjk_quote_depth.saturating_sub(1),
            '。' | '！' | '？' | '.' | '!' | '?'
                if bracket_depth == 0
                    && paren_depth == 0
                    && !in_ascii_quote
                    && cjk_quote_depth == 0 =>
            {
                let is_cjk_end = matches!(ch, '。' | '！' | '？');
                if ch == '.' && is_western_abbreviation_before_dot(&chars, i) {
                    i += 1;
                    continue;
                }
                let mut end_idx = i + 1;
                let mut end_byte = if end_idx < chars.len() {
                    chars[end_idx].0
                } else {
                    text.len()
                };
                // Keep immediately attached footnote/citation markers (`[[3|[1]]]`) glued to this sentence.
                while end_byte < text.len() && text[end_byte..].starts_with("[[") {
                    if let Some(rel_close) =
                        find_matching_double_bracket_close(&text[end_byte + 2..])
                    {
                        let inner = &text[end_byte + 2..end_byte + 2 + rel_close];
                        let is_footnote = inner
                            .split_once('|')
                            .is_some_and(|(_, rhs)| rhs.trim_start().starts_with('['))
                            || inner.starts_with("img");
                        if is_footnote {
                            end_byte = end_byte + 2 + rel_close + 2;
                            while end_idx < chars.len() && chars[end_idx].0 < end_byte {
                                end_idx += 1;
                            }
                            continue;
                        }
                    }
                    break;
                }

                let mut ws_idx = end_idx;
                while ws_idx < chars.len() && chars[ws_idx].1.is_whitespace() {
                    ws_idx += 1;
                }
                if (is_cjk_end || ws_idx > end_idx) && ws_idx < chars.len() {
                    let next_byte = chars[ws_idx].0;
                    let next_ch = chars[ws_idx].1;
                    let next_starts_sentence = next_ch.is_uppercase()
                        || next_ch.is_ascii_digit()
                        || matches!(next_ch, '"' | '“' | '\'' | '‘' | '「' | '『')
                        || text[next_byte..].starts_with("[[")
                        || !next_ch.is_ascii();
                    if next_starts_sentence {
                        let piece = text[sent_start_byte..end_byte].trim();
                        if !piece.is_empty() {
                            raw_sentences.push(piece.to_string());
                            sent_start_byte = next_byte;
                            i = ws_idx;
                            continue;
                        }
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }

    if sent_start_byte < text.len() {
        let tail = text[sent_start_byte..].trim();
        if !tail.is_empty() {
            raw_sentences.push(tail.to_string());
        }
    }
    if raw_sentences.len() < 2 {
        return None;
    }

    let mut grouped: Vec<String> = Vec::with_capacity(raw_sentences.len());
    for sent in raw_sentences {
        let s_len = sent.chars().count();
        if let Some(prev) = grouped.last_mut() {
            let p_len = prev.chars().count();
            let should_merge = if merge_short_tail {
                (p_len < 160 && p_len + 1 + s_len <= 340) || s_len < 60
            } else {
                s_len < 12 || p_len < 12
            };
            if should_merge {
                if !prev.ends_with(['。', '！', '？']) {
                    prev.push(' ');
                }
                prev.push_str(&sent);
                continue;
            }
        }
        grouped.push(sent);
    }

    (grouped.len() >= 2).then_some(grouped)
}

pub fn split_long_paragraph_sentences(text: &str) -> Option<Vec<String>> {
    split_paragraph_sentences_inner(text, 340, true)
}

pub fn split_paragraph_sentences_for_refinement(text: &str) -> Option<Vec<String>> {
    split_paragraph_sentences_inner(text, 100, false)
}

fn join_translated_sentences(parts: &[String], norm_target: &str) -> String {
    let sep = if matches!(norm_target, "Japanese" | "Chinese" | "Traditional Chinese") {
        ""
    } else {
        " "
    };
    let mut joined = String::new();
    for part in parts {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !joined.is_empty() {
            joined.push_str(sep);
        }
        joined.push_str(trimmed);
    }
    joined
}

pub fn looks_like_prompt_echo(source_text: &str, out: &str) -> bool {
    const ECHO_PHRASES: &[&str] = &[
        "마커를 그대로 유지",
        "마커는 그대로 유지",
        "마커도 보존한",
        "배경 정보를 고려하여",
        "추가 설명 없이",
        "preserving [[0|...]]",
        "Preserve [[0|...]]",
        "without additional explanation",
        "Reference the following translations",
        "\" translates to \"",
        "translates to \"",
        "다음 번역을 참고",
        "번역할 것",
        "번역 할 것",
        "으로 번역할",
        "로 번역할",
        "Mandatory Glossary",
        "do NOT translate",
        "keep verbatim",
        "参考下面的翻译",
        "topic:",
        "主题：",
        "主题:",
        "主题为",
        "主題為",
        "主題：",
        "主題:",
        "トピック：",
        "トピック:",
        "背景信息：",
        "背景信息:",
        "背景資訊：",
        "背景資訊:",
        "背景情報：",
        "背景情報:",
        "[背景情報]",
        "[背景資訊]",
        "[background information]",
        "翻訳結果：",
        "翻譯結果：",
        "譯文：",
        "[訳文]",
        "[背景 정보]",
        "[배경 정보]",
    ];
    let out_lower = out.to_ascii_lowercase();
    let src_lower = source_text.to_ascii_lowercase();
    if ECHO_PHRASES
        .iter()
        .any(|phrase| {
            let pl = phrase.to_ascii_lowercase();
            out_lower.contains(&pl) && !src_lower.contains(&pl)
        })
    {
        return true;
    }
    false
}

#[inline]
fn glossary_rule_target(rule: &crate::ai::GlossaryRule) -> &str {
    if rule.do_not_translate || rule.translation.trim().is_empty() {
        rule.source.trim()
    } else {
        rule.translation.trim()
    }
}

fn find_glossary_match_range(haystack: &str, term: &str) -> Option<(usize, usize)> {
    let needle = term.trim();
    if needle.is_empty() {
        return None;
    }
    let hay_lower = haystack.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    let need_start_boundary = needle
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    let need_end_boundary = needle
        .chars()
        .last()
        .is_some_and(|c| c.is_ascii_alphanumeric());

    let mut search_from = 0usize;
    while let Some(rel) = hay_lower[search_from..].find(&needle_lower) {
        let start = search_from + rel;
        let end = start + needle_lower.len();
        if !haystack.is_char_boundary(start) || !haystack.is_char_boundary(end) {
            search_from = search_from.saturating_add(1);
            while search_from < hay_lower.len() && !hay_lower.is_char_boundary(search_from) {
                search_from += 1;
            }
            continue;
        }
        let start_ok = !need_start_boundary
            || haystack[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
        let end_ok = !need_end_boundary
            || haystack[end..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
        if start_ok && end_ok {
            return Some((start, end));
        }
        search_from = end.max(start + 1);
    }
    None
}

pub fn filter_segment_glossary(
    source_text: &str,
    glossary: &[crate::ai::GlossaryRule],
) -> Vec<crate::ai::GlossaryRule> {
    if glossary.is_empty() || source_text.trim().is_empty() {
        return Vec::new();
    }
    glossary
        .iter()
        .filter(|rule| {
            let src = rule.source.trim();
            if src.is_empty() {
                return false;
            }
            find_glossary_match_range(source_text, src).is_some()
                || rule
                    .aliases
                    .iter()
                    .any(|alias| find_glossary_match_range(source_text, alias).is_some())
        })
        .cloned()
        .collect()
}

pub fn glossary_exact_segment_shortcut(
    source_text: &str,
    glossary: &[crate::ai::GlossaryRule],
) -> Option<String> {
    let trimmed = source_text.trim();
    if trimmed.is_empty() || glossary.is_empty() {
        return None;
    }
    for rule in glossary {
        let tgt = glossary_rule_target(rule);
        if trimmed.eq_ignore_ascii_case(rule.source.trim())
            || rule
                .aliases
                .iter()
                .any(|a| trimmed.eq_ignore_ascii_case(a.trim()))
        {
            return Some(tgt.to_string());
        }
    }
    if trimmed.starts_with("[[")
        && trimmed.ends_with("]]")
        && let Some(close) = find_matching_double_bracket_close(&trimmed[2..])
        && 2 + close + 2 == trimmed.len()
    {
        let inner = &trimmed[2..2 + close];
        if let Some((id_part, body)) = inner.split_once('|')
            && id_part.trim().chars().all(|c| c.is_ascii_digit())
        {
            let body_trim = body.trim();
            for rule in glossary {
                let tgt = glossary_rule_target(rule);
                if body_trim.eq_ignore_ascii_case(rule.source.trim())
                    || rule
                        .aliases
                        .iter()
                        .any(|a| body_trim.eq_ignore_ascii_case(a.trim()))
                {
                    return Some(format!("[[{}|{tgt}]]", id_part.trim()));
                }
            }
        }
    }
    None
}

fn is_dnt_glossary_rule(rule: &crate::ai::GlossaryRule, target: &str) -> bool {
    !target.is_empty() && (rule.do_not_translate || target.eq_ignore_ascii_case(rule.source.trim()))
}

fn should_skip_parenthetical_glossary_replacement(
    accumulated_out: &str,
    after: &str,
    term: &str,
    target: &str,
    skip_if_already_target: bool,
) -> bool {
    let Some((t_start, t_end)) = find_glossary_match_range(target, term) else {
        return false;
    };
    let t_prefix_no_sp: String = target[..t_start]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let t_suffix_no_sp: String = target[t_end..]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if !t_prefix_no_sp.is_empty() {
        let out_no_sp: String = accumulated_out
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let after_no_sp: String = after
            .chars()
            .take(target.chars().count() + 4)
            .filter(|c| !c.is_whitespace())
            .collect();
        if out_no_sp.ends_with(&t_prefix_no_sp)
            && (t_suffix_no_sp.is_empty() || after_no_sp.starts_with(&t_suffix_no_sp))
        {
            return true;
        }
    }
    let _ = skip_if_already_target;
    if target.contains('(')
        && t_prefix_no_sp.contains('(')
        && accumulated_out.trim_end().ends_with('(')
        && after.trim_start().starts_with(')')
    {
        return true;
    }
    false
}

fn replace_glossary_terms(
    text: &str,
    rule: &crate::ai::GlossaryRule,
    target: &str,
    skip_if_already_target: bool,
) -> String {
    let mut terms = Vec::with_capacity(1 + rule.aliases.len());
    let main = rule.source.trim();
    if !main.is_empty() {
        terms.push(main);
    }
    for alias in &rule.aliases {
        let a = alias.trim();
        if !a.is_empty() {
            terms.push(a);
        }
    }
    terms.sort_by_key(|t| std::cmp::Reverse(t.len()));

    let mut cur = text.to_string();
    for term in terms {
        let mut out = String::with_capacity(cur.len());
        let mut rest = cur.as_str();
        while let Some((start, end)) = find_glossary_match_range(rest, term) {
            out.push_str(&rest[..start]);
            let after = &rest[end..];
            if (skip_if_already_target
                && (&rest[start..end] == target || rest[start..].starts_with(target)))
                || should_skip_parenthetical_glossary_replacement(
                    &out,
                    after,
                    term,
                    target,
                    skip_if_already_target,
                )
            {
                out.push_str(&rest[start..end]);
            } else {
                out.push_str(target);
            }
            rest = after;
        }
        out.push_str(rest);
        cur = out;
    }
    cur
}

fn wrap_dnt_glossary_terms_with_backticks(
    text: &str,
    source_text_lower: &str,
    rule: &crate::ai::GlossaryRule,
    target: &str,
) -> String {
    let wrapped_tgt_lower = format!("`{}`", target.to_lowercase());
    if source_text_lower.contains(&wrapped_tgt_lower) {
        return text.to_string();
    }
    let mut terms = Vec::with_capacity(1 + rule.aliases.len());
    let main = rule.source.trim();
    if !main.is_empty() {
        terms.push(main);
    }
    for alias in &rule.aliases {
        let a = alias.trim();
        if !a.is_empty() {
            terms.push(a);
        }
    }
    terms.sort_by_key(|t| std::cmp::Reverse(t.len()));

    let mut cur = text.to_string();
    for term in terms {
        let mut out = String::with_capacity(cur.len() + 8);
        let mut rest = cur.as_str();
        while let Some((start, end)) = find_glossary_match_range(rest, term) {
            let before = &rest[..start];
            let after = &rest[end..];
            let already_wrapped =
                before.trim_end().ends_with('`') && after.trim_start().starts_with('`');
            let touches_backtick = before.ends_with('`') || after.starts_with('`');
            out.push_str(before);
            if already_wrapped || touches_backtick {
                out.push_str(&rest[start..end]);
            } else {
                out.push('`');
                out.push_str(target);
                out.push('`');
            }
            rest = after;
        }
        out.push_str(rest);
        cur = out;
    }
    cur
}

fn unwrap_synthetic_dnt_backticks(
    out: &mut String,
    source_text_lower: &str,
    rule: &crate::ai::GlossaryRule,
    target: &str,
) {
    let wrapped_tgt_lower = format!("`{}`", target.to_lowercase());
    if source_text_lower.contains(&wrapped_tgt_lower) {
        return;
    }
    let mut candidates = vec![target];
    let main = rule.source.trim();
    if !main.is_empty() && !main.eq_ignore_ascii_case(target) {
        candidates.push(main);
    }
    for alias in &rule.aliases {
        let a = alias.trim();
        if !a.is_empty() {
            candidates.push(a);
        }
    }
    let source_lower = source_text_lower;
    for (open_ch, close_ch) in [
        ('`', '`'),
        ('‘', '’'),
        ('\'', '\''),
        ('“', '”'),
        ('"', '"'),
    ] {
        let already_in_src = candidates.iter().any(|c| {
            source_lower.contains(&format!("{open_ch}{}{close_ch}", c.to_lowercase()))
        });
        if already_in_src {
            continue;
        }
        let mut rebuilt = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(open) = rest.find(open_ch) {
            rebuilt.push_str(&rest[..open]);
            let after_open = &rest[open + open_ch.len_utf8()..];
            if let Some(close) = after_open.find(close_ch) {
                let inner = after_open[..close].trim();
                if candidates.iter().any(|c| inner.eq_ignore_ascii_case(c)) {
                    rebuilt.push_str(target);
                    rest = &after_open[close + close_ch.len_utf8()..];
                    continue;
                }
            }
            rebuilt.push(open_ch);
            rest = after_open;
        }
        rebuilt.push_str(rest);
        *out = rebuilt;
    }
}

pub fn apply_glossary_pre_substitute(
    source_text: &str,
    glossary: &[crate::ai::GlossaryRule],
) -> String {
    if glossary.is_empty() {
        return source_text.to_string();
    }
    let source_lower = source_text.to_lowercase();
    let mut cur = source_text.to_string();
    for rule in glossary {
        let tgt = glossary_rule_target(rule);
        if tgt.is_empty() {
            continue;
        }
        if is_dnt_glossary_rule(rule, tgt) {
            cur = wrap_dnt_glossary_terms_with_backticks(&cur, &source_lower, rule, tgt);
        } else {
            cur = replace_glossary_terms(&cur, rule, tgt, false);
        }
    }
    cur
}

fn infer_korean_particle_batchim_for_term(term: &str) -> Option<bool> {
    let cleaned = term.trim_end_matches([
        '》', '』', '」', '〉', '】', '”', '’', '"', '\'', ')', ']', '`',
    ]);
    let last_ch = cleaned.chars().last()?;
    if ('가'..='힣').contains(&last_ch) {
        return Some(has_korean_final_consonant(last_ch));
    }
    let lower = cleaned.to_ascii_lowercase();
    if [
        "ware", "core", "node", "code", "mode", "api", "cli", "ui", "ux", "cpu", "gpu", "uri",
        "os", "js", "ts", "css", "https", "tls", "dns", "saas", "k8s",
    ]
    .iter()
    .any(|suf| lower.ends_with(suf))
        || (matches!(last_ch, 'a' | 'i' | 'o' | 'u' | 'A' | 'I' | 'O' | 'U')
            && cleaned.chars().any(|c| c.is_ascii_alphabetic()))
    {
        return Some(false);
    }
    if ["sql", "html", "xml", "yaml", "toml", "url", "ssl", "ttl", "acl", "wsl"]
        .iter()
        .any(|suf| lower.ends_with(suf))
    {
        return Some(true);
    }
    None
}

fn fix_korean_particle_after_term(text: &str, term: &str) -> String {
    let trimmed_term = term.trim();
    if trimmed_term.is_empty() || !text.contains(trimmed_term) {
        return text.to_string();
    }
    let Some(has_batchim) = infer_korean_particle_batchim_for_term(trimmed_term) else {
        return text.to_string();
    };
    let mut out = String::with_capacity(text.len() + 8);
    let mut rest = text;
    while let Some(pos) = rest.find(trimmed_term) {
        let after_term_idx = pos + trimmed_term.len();
        out.push_str(&rest[..after_term_idx]);
        let mut rem = &rest[after_term_idx..];
        while let Some(ch) = rem.chars().next() {
            if matches!(
                ch,
                '》' | '』' | '」' | '〉' | '】' | '”' | '’' | '"' | '\'' | ')' | ']'
            ) {
                out.push(ch);
                rem = &rem[ch.len_utf8()..];
            } else {
                break;
            }
        }
        if let Some(particle) = rem.chars().next() {
            let after_particle = &rem[particle.len_utf8()..];
            let next_is_sep = after_particle.is_empty()
                || after_particle.starts_with(|c: char| {
                    c.is_whitespace() || matches!(c, ',' | '.' | '!' | '?' | ';' | ':' | ')' | ']')
                });
            if next_is_sep {
                let fixed = match particle {
                    '는' | '은' => Some(if has_batchim { '은' } else { '는' }),
                    '가' | '이' => Some(if has_batchim { '이' } else { '가' }),
                    '를' | '을' => Some(if has_batchim { '을' } else { '를' }),
                    '와' | '과' => Some(if has_batchim { '과' } else { '와' }),
                    _ => None,
                };
                if let Some(replacement) = fixed {
                    out.push(replacement);
                    rest = after_particle;
                    continue;
                }
            }
        }
        rest = rem;
    }
    out.push_str(rest);
    out
}

fn glossary_rule_appears_in_output(out: &str, rule: &crate::ai::GlossaryRule, tgt: &str) -> bool {
    if find_glossary_match_range(out, tgt).is_some() {
        return true;
    }
    let main = rule.source.trim();
    if !main.is_empty() && find_glossary_match_range(out, main).is_some() {
        return true;
    }
    rule.aliases
        .iter()
        .any(|a| !a.trim().is_empty() && find_glossary_match_range(out, a).is_some())
}

fn recover_corrupted_single_synthetic_dnt_backtick(
    source_text: &str,
    out: &mut String,
    glossary: &[crate::ai::GlossaryRule],
) {
    if source_text.contains('`') || out.matches('`').count() != 2 {
        return;
    }
    let mut missing_dnt_targets: Vec<&str> = Vec::new();
    for rule in glossary {
        let tgt = glossary_rule_target(rule);
        if !tgt.is_empty()
            && is_dnt_glossary_rule(rule, tgt)
            && !glossary_rule_appears_in_output(out, rule, tgt)
        {
            missing_dnt_targets.push(tgt);
        }
    }
    if missing_dnt_targets.len() != 1 {
        return;
    }
    let Some(start) = out.find('`') else {
        return;
    };
    let Some(rel_end) = out[start + 1..].find('`') else {
        return;
    };
    let end = start + 1 + rel_end;
    let inner = out[start + 1..end].trim();
    if !inner.is_empty() && inner.chars().count() <= 48 && !inner.contains('\n') {
        out.replace_range(start..=end, missing_dnt_targets[0]);
    }
}

fn has_missing_dnt_glossary_term(
    out: &str,
    seg_glossary: &[crate::ai::GlossaryRule],
) -> bool {
    if seg_glossary.is_empty() {
        return false;
    }
    seg_glossary.iter().any(|rule| {
        let tgt = glossary_rule_target(rule);
        !tgt.is_empty()
            && is_dnt_glossary_rule(rule, tgt)
            && find_glossary_match_range(out, tgt).is_none()
    })
}

pub fn apply_glossary_post_enforce(
    source_text: &str,
    out: &mut String,
    glossary: &[crate::ai::GlossaryRule],
) {
    if glossary.is_empty() || out.trim().is_empty() {
        return;
    }
    let source_lower = source_text.to_lowercase();
    for rule in glossary {
        let tgt = glossary_rule_target(rule);
        if tgt.is_empty() {
            continue;
        }
        if is_dnt_glossary_rule(rule, tgt) {
            unwrap_synthetic_dnt_backticks(out, &source_lower, rule, tgt);
        }
        *out = replace_glossary_terms(out, rule, tgt, true);
        *out = fix_korean_particle_after_term(out, tgt);
    }
    recover_corrupted_single_synthetic_dnt_backtick(source_text, out, glossary);
    for rule in glossary {
        let tgt = glossary_rule_target(rule);
        if !tgt.is_empty() {
            *out = fix_korean_particle_after_term(out, tgt);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn process_worker_translation_batch(
    session: &mut HyMt2Session<'_>,
    model: &LlamaModel,
    uses_hy_template: bool,
    chat_template: Option<&LlamaChatTemplate>,
    segments: &[SegmentInput],
    target_language: &str,
    style: &str,
    page_title: Option<&str>,
    glossary: &[crate::ai::GlossaryRule],
    mut history: Vec<ContextPair>,
    max_ctx_size: u32,
    cancel: &CancellationToken,
    progress_tx: &tokio::sync::mpsc::UnboundedSender<SegmentResult>,
) -> Result<Vec<ContextPair>, String> {
    let can_parallel = session.n_seq_max > 1
        && !matches!(style.trim(), "novel" | "auto:novel")
        && !session.family.capabilities().prefer_clean_context_per_request;
    let mut batch_cache: HashMap<String, String> = HashMap::new();
    if !can_parallel {
        for seg in segments {
            if cancel.is_cancelled() {
                return Err("번역을 취소했습니다.".into());
            }
            let dedup_key = seg.text.trim();
            if let Some(cached_tr) = batch_cache.get(dedup_key) {
                let _ = progress_tx.send(SegmentResult {
                    id: seg.id.clone(),
                    translation: cached_tr.clone(),
                    uncertain: false,
                    notes: Vec::new(),
                    cached: true,
                });
                continue;
            }
            let translated_text = translate_segment_sequential(
                session,
                model,
                uses_hy_template,
                chat_template,
                &seg.text,
                target_language,
                style,
                page_title,
                glossary,
                &mut history,
                max_ctx_size,
                cancel,
            )?;
            if !dedup_key.is_empty() {
                batch_cache.insert(dedup_key.to_string(), translated_text.clone());
            }
            let _ = progress_tx.send(SegmentResult {
                id: seg.id.clone(),
                translation: translated_text,
                uncertain: false,
                notes: Vec::new(),
                cached: false,
            });
        }
        return Ok(history);
    }

    let mut idx = 0usize;
    while idx < segments.len() {
        if cancel.is_cancelled() {
            return Err("번역을 취소했습니다.".into());
        }
        let first_key = segments[idx].text.trim();
        if let Some(cached_tr) = batch_cache.get(first_key) {
            let _ = progress_tx.send(SegmentResult {
                id: segments[idx].id.clone(),
                translation: cached_tr.clone(),
                uncertain: false,
                notes: Vec::new(),
                cached: true,
            });
            idx += 1;
            continue;
        }
        if !is_parallel_gpu_candidate(&segments[idx].text)
            && shortcut_translation(&segments[idx].text, target_language).is_none()
        {
            let seg = &segments[idx];
            let translated_text = translate_segment_sequential(
                session,
                model,
                uses_hy_template,
                chat_template,
                &seg.text,
                target_language,
                style,
                page_title,
                glossary,
                &mut history,
                max_ctx_size,
                cancel,
            )?;
            if !first_key.is_empty() {
                batch_cache.insert(first_key.to_string(), translated_text.clone());
            }
            let _ = progress_tx.send(SegmentResult {
                id: seg.id.clone(),
                translation: translated_text,
                uncertain: false,
                notes: Vec::new(),
                cached: false,
            });
            idx += 1;
            continue;
        }

        let start = idx;
        let mut unique_indices: Vec<usize> = Vec::new();
        let mut span_key_to_rep: HashMap<String, usize> = HashMap::new();
        let mut span_dups_by_rep: HashMap<usize, Vec<usize>> = HashMap::new();

        while idx < segments.len() {
            let text = &segments[idx].text;
            let trimmed = text.trim();
            if let Some(cached_tr) = batch_cache.get(trimmed) {
                let _ = progress_tx.send(SegmentResult {
                    id: segments[idx].id.clone(),
                    translation: cached_tr.clone(),
                    uncertain: false,
                    notes: Vec::new(),
                    cached: true,
                });
                idx += 1;
            } else if let Some(shortcut) = shortcut_translation(text, target_language) {
                let _ = progress_tx.send(SegmentResult {
                    id: segments[idx].id.clone(),
                    translation: shortcut,
                    uncertain: false,
                    notes: Vec::new(),
                    cached: false,
                });
                idx += 1;
            } else if is_parallel_gpu_candidate(text) {
                if let Some(&rep_pos) = span_key_to_rep.get(trimmed) {
                    span_dups_by_rep.entry(rep_pos).or_default().push(idx);
                } else {
                    let rep_pos = unique_indices.len();
                    span_key_to_rep.insert(trimmed.to_string(), rep_pos);
                    unique_indices.push(idx);
                }
                idx += 1;
            } else {
                break;
            }
        }

        if unique_indices.len() >= 2 {
            let batch_inputs: Vec<&SegmentInput> =
                unique_indices.iter().map(|&i| &segments[i]).collect();
            let dup_refs: Vec<Vec<&SegmentInput>> = (0..unique_indices.len())
                .map(|rep_pos| {
                    span_dups_by_rep
                        .get(&rep_pos)
                        .map(|idxs| idxs.iter().map(|&i| &segments[i]).collect())
                        .unwrap_or_default()
                })
                .collect();
            let batch_outputs = translate_parallel_batch(
                session,
                model,
                uses_hy_template,
                chat_template,
                &batch_inputs,
                &dup_refs,
                target_language,
                style,
                page_title,
                glossary,
                max_ctx_size,
                cancel,
                progress_tx,
            )?;
            for (seg_ref, translated) in batch_inputs.iter().zip(batch_outputs.iter()) {
                let k = seg_ref.text.trim();
                if !k.is_empty() {
                    batch_cache.insert(k.to_string(), translated.clone());
                }
                push_history_pair(&mut history, &seg_ref.text, translated);
            }
        } else if let Some(&only_idx) = unique_indices.first() {
            let seg = &segments[only_idx];
            let translated_text = translate_segment_sequential(
                session,
                model,
                uses_hy_template,
                chat_template,
                &seg.text,
                target_language,
                style,
                page_title,
                glossary,
                &mut history,
                max_ctx_size,
                cancel,
            )?;
            let k = seg.text.trim();
            if !k.is_empty() {
                batch_cache.insert(k.to_string(), translated_text.clone());
            }
            let _ = progress_tx.send(SegmentResult {
                id: seg.id.clone(),
                translation: translated_text.clone(),
                uncertain: false,
                notes: Vec::new(),
                cached: false,
            });
            if let Some(dup_idxs) = span_dups_by_rep.get(&0) {
                for &dup_i in dup_idxs {
                    let _ = progress_tx.send(SegmentResult {
                        id: segments[dup_i].id.clone(),
                        translation: translated_text.clone(),
                        uncertain: false,
                        notes: Vec::new(),
                        cached: true,
                    });
                }
            }
        } else if start == idx {
            idx += 1;
        }
    }

    Ok(history)
}

#[inline]
#[allow(dead_code)]
fn has_stop_marker(output: &str) -> bool {
    output.contains("<｜hy_place▁holder▁no▁2｜>")
        || output.contains("<｜hy_EOT｜>")
        || output.contains("<｜hy_User｜>")
        || output.contains("<|im_end|>")
        || output.contains("<|endoftext|>")
        || output.contains("<|im_start|>")
        || output.contains("<turn|>")
        || output.contains("<|turn>")
        || output.contains("<end_of_turn>")
        || output.contains("<start_of_turn>")
        || output.contains("[|endofturn|]")
        || output.contains("<|eot_id|>")
}

#[inline]
pub fn has_stop_marker_for_family(family: ModelFamily, output: &str) -> bool {
    match family {
        ModelFamily::HyMt2 | ModelFamily::HyMt3 => {
            output.contains("<｜hy_place▁holder▁no▁2｜>")
                || output.contains("<｜hy_EOT｜>")
                || output.contains("<｜hy_User｜>")
        }
        ModelFamily::Qwen35 => {
            output.contains("<|im_end|>")
                || output.contains("<|endoftext|>")
                || output.contains("<|im_start|>")
        }
        ModelFamily::Gemma4 => {
            output.contains("<turn|>")
                || output.contains("<|turn>")
                || output.contains("<end_of_turn>")
                || output.contains("<start_of_turn>")
        }
    }
}

#[inline]
fn piece_might_complete_stop_marker(piece: &[u8]) -> bool {
    piece
        .iter()
        .any(|&b| matches!(b, b'<' | b'>' | b'[' | b']'))
}

struct RepetitionGuard {
    tokens: Vec<llama_cpp_2::token::LlamaToken>,
    byte_starts: Vec<usize>,
}

impl RepetitionGuard {
    fn new() -> Self {
        Self {
            tokens: Vec::with_capacity(64),
            byte_starts: Vec::with_capacity(64),
        }
    }

    /// Records the generated token (and the byte offset in `output` BEFORE its text was appended)
    /// and returns `Some(truncate_len)` when a runaway repetition loop is detected.
    fn push_and_check(
        &mut self,
        token: llama_cpp_2::token::LlamaToken,
        pre_append_byte_len: usize,
    ) -> Option<usize> {
        self.tokens.push(token);
        self.byte_starts.push(pre_append_byte_len);
        let n = self.tokens.len();

        // 1. Single identical token repeated 12+ times consecutively.
        if n >= 12 && self.tokens[n - 12..n].iter().all(|&t| t == token) {
            return Some(self.byte_starts[n - 11]);
        }

        // 2. Repeating n-gram cycles (period p in 2..=12) repeating enough consecutive times (>= 12 tokens).
        for p in 2..=12usize {
            let reps = if p <= 3 { 4 } else { 3 };
            let span = p * reps;
            if n < span {
                continue;
            }
            let tail_start = n - span;
            let pat = &self.tokens[n - p..n];
            let mut matched = true;
            for r in 0..(reps - 1) {
                let slice = &self.tokens[tail_start + r * p..tail_start + (r + 1) * p];
                if slice != pat {
                    matched = false;
                    break;
                }
            }
            if matched {
                return Some(self.byte_starts[tail_start + p]);
            }
        }

        if self.tokens.len() > 128 {
            let drop_count = 64;
            self.tokens.drain(..drop_count);
            self.byte_starts.drain(..drop_count);
        }
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryMode {
    Primary,
    Stage1Retry,
    Stage2Clean,
}

#[allow(dead_code)]
fn build_sampler(model: &LlamaModel, style: &str) -> LlamaSampler {
    build_sampler_for_mode(model, style, RetryMode::Primary, &[])
}

#[allow(dead_code)]
fn build_retry_sampler(model: &LlamaModel, style: &str) -> LlamaSampler {
    build_sampler_for_mode(model, style, RetryMode::Stage1Retry, &[])
}

fn build_sampler_for_mode(
    model: &LlamaModel,
    style: &str,
    mode: RetryMode,
    banned_tokens: &[LlamaToken],
) -> LlamaSampler {
    build_sampler_for_mode_and_family(model, ModelFamily::HyMt2, style, mode, banned_tokens)
}

fn build_sampler_for_mode_and_family(
    model: &LlamaModel,
    family: ModelFamily,
    style: &str,
    mode: RetryMode,
    banned_tokens: &[LlamaToken],
) -> LlamaSampler {
    let is_polished = style.trim() == "polished";
    let n_vocab = model.vocab().n_tokens();
    let biases: Vec<LlamaLogitBias> = banned_tokens
        .iter()
        .map(|&tok| LlamaLogitBias::new(tok, -10_000.0))
        .collect();
    let mut chain = Vec::with_capacity(8);
    if !biases.is_empty() {
        chain.push(LlamaSampler::logit_bias(n_vocab, &biases));
    }
    match (family, mode) {
        (ModelFamily::HyMt3, RetryMode::Primary) => {
            chain.extend([
                LlamaSampler::penalties(n_vocab, 64, 1.05, 0.0, 0.0),
                LlamaSampler::top_k(20),
                LlamaSampler::top_p(0.85, 1),
                LlamaSampler::temp(0.10),
                LlamaSampler::dist(42),
            ]);
        }
        (ModelFamily::Qwen35, RetryMode::Primary) => {
            chain.extend([
                LlamaSampler::penalties(n_vocab, 64, 1.05, 0.0, 0.0),
                LlamaSampler::top_k(20),
                LlamaSampler::top_p(0.85, 1),
                LlamaSampler::min_p(0.05, 1),
                LlamaSampler::temp(0.20),
                LlamaSampler::dist(42),
            ]);
        }
        (ModelFamily::Gemma4, RetryMode::Primary) => {
            chain.extend([
                LlamaSampler::penalties(n_vocab, 64, 1.05, 0.0, 0.0),
                LlamaSampler::top_k(40),
                LlamaSampler::top_p(0.90, 1),
                LlamaSampler::min_p(0.05, 1),
                LlamaSampler::temp(0.15),
                LlamaSampler::dist(42),
            ]);
        }
        (_, RetryMode::Primary) => {
            if is_polished {
                let (temp, rep_penalty, top_p) = hy_mt2_sampling_params(style);
                chain.extend([
                    LlamaSampler::penalties(n_vocab, 64, rep_penalty, 0.0, 0.0),
                    LlamaSampler::top_k(20),
                    LlamaSampler::top_p(top_p, 1),
                    LlamaSampler::temp(temp),
                    LlamaSampler::dist(42),
                ]);
            } else {
                chain.push(LlamaSampler::greedy());
            }
        }
        (ModelFamily::Qwen35 | ModelFamily::Gemma4, RetryMode::Stage1Retry) => {
            chain.extend([
                LlamaSampler::penalties(n_vocab, 64, 1.05, 0.0, 0.0),
                LlamaSampler::top_k(24),
                LlamaSampler::min_p(0.06, 1),
                LlamaSampler::temp(0.16),
                LlamaSampler::dist(17),
            ]);
        }
        (_, RetryMode::Stage1Retry) => {
            if is_polished {
                chain.push(LlamaSampler::greedy());
            } else {
                chain.extend([
                    LlamaSampler::penalties(n_vocab, 64, 1.02, 0.0, 0.0),
                    LlamaSampler::top_k(24),
                    LlamaSampler::min_p(0.06, 1),
                    LlamaSampler::temp(0.16),
                    LlamaSampler::dist(17),
                ]);
            }
        }
        (ModelFamily::Qwen35 | ModelFamily::Gemma4, RetryMode::Stage2Clean) => {
            chain.extend([
                LlamaSampler::penalties(n_vocab, 64, 1.05, 0.0, 0.0),
                LlamaSampler::top_k(40),
                LlamaSampler::min_p(0.01, 1),
                LlamaSampler::temp(0.35),
                LlamaSampler::dist(73),
            ]);
        }
        (_, RetryMode::Stage2Clean) => {
            chain.extend([
                LlamaSampler::penalties(n_vocab, 64, 1.04, 0.0, 0.0),
                LlamaSampler::top_k(40),
                LlamaSampler::min_p(0.01, 1),
                LlamaSampler::temp(0.35),
                LlamaSampler::dist(73),
            ]);
        }
    }
    LlamaSampler::chain_simple(chain)
}

pub fn piece_produces_utf8_error(pending: &[u8], piece: &[u8]) -> bool {
    if pending.is_empty() && std::str::from_utf8(piece).is_ok() {
        return false;
    }
    let mut combined = Vec::with_capacity(pending.len() + piece.len());
    combined.extend_from_slice(pending);
    combined.extend_from_slice(piece);
    match std::str::from_utf8(&combined) {
        Ok(_) => false,
        Err(e) => e.error_len().is_some(),
    }
}

pub fn update_pending_utf8(pending: &mut Vec<u8>, piece: &[u8]) {
    if pending.is_empty() {
        match std::str::from_utf8(piece) {
            Ok(_) => return,
            Err(e) if e.error_len().is_none() => {
                pending.extend_from_slice(&piece[e.valid_up_to()..]);
                return;
            }
            Err(_) => {}
        }
    }
    let mut combined = Vec::with_capacity(pending.len() + piece.len());
    combined.extend_from_slice(pending);
    combined.extend_from_slice(piece);
    pending.clear();
    let mut slice = combined.as_slice();
    while !slice.is_empty() {
        match std::str::from_utf8(slice) {
            Ok(_) => break,
            Err(e) => {
                if let Some(err_len) = e.error_len() {
                    let next = e.valid_up_to() + err_len;
                    slice = &slice[next.min(slice.len())..];
                } else {
                    pending.extend_from_slice(&slice[e.valid_up_to()..]);
                    break;
                }
            }
        }
    }
}

pub fn output_tail_forms_ko_latin_hybrid(existing_output: &str, piece: &str) -> bool {
    if piece.is_empty() || !piece.chars().any(|c| c.is_ascii_lowercase()) {
        return false;
    }
    let tail_prev: String = existing_output
        .chars()
        .rev()
        .take(24)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if tail_prev.contains('`') {
        let bt_count = existing_output.chars().filter(|&c| c == '`').count();
        if bt_count % 2 == 1 {
            return false;
        }
    }
    let combined = format!("{tail_prev}{piece}");
    let Some(last_tok) = combined.split_whitespace().last() else {
        return false;
    };
    if last_tok.contains("[[")
        || last_tok.contains("http")
        || last_tok
            .chars()
            .any(|c| c.is_ascii_digit() || matches!(c, '/' | '@' | '_' | '.'))
    {
        return false;
    }
    let tchars: Vec<char> = last_tok.chars().collect();
    for k in 0..tchars.len() {
        if ('\u{AC00}'..='\u{D7A3}').contains(&tchars[k])
            && k + 2 < tchars.len()
            && tchars[k + 1].is_ascii_lowercase()
            && tchars[k + 2].is_ascii_lowercase()
        {
            return true;
        }
    }
    false
}

fn piece_violates_clean_step_script(
    pending_utf8: &[u8],
    piece: &[u8],
    existing_output: &str,
    norm_target: &str,
    src_has_cyrillic: bool,
    src_has_arabic: bool,
    src_has_thai: bool,
) -> bool {
    let mut combined = Vec::with_capacity(pending_utf8.len() + piece.len());
    combined.extend_from_slice(pending_utf8);
    combined.extend_from_slice(piece);

    let (valid_str, tail_incomplete): (&str, &[u8]) = match std::str::from_utf8(&combined) {
        Ok(s) => (s, &[]),
        Err(e) => {
            if e.error_len().is_some() {
                return false;
            }
            let valid = std::str::from_utf8(&combined[..e.valid_up_to()]).unwrap_or("");
            (valid, &combined[e.valid_up_to()..])
        }
    };

    if !tail_incomplete.is_empty() {
        let b0 = tail_incomplete[0];
        if !src_has_cyrillic && (0xD0..=0xD3).contains(&b0) {
            return true;
        }
        if !src_has_arabic && (0xD8..=0xDB).contains(&b0) {
            return true;
        }
        if !src_has_thai
            && tail_incomplete.len() >= 2
            && b0 == 0xE0
            && (0xB8..=0xB9).contains(&tail_incomplete[1])
        {
            return true;
        }
        if norm_target == "Korean"
            && tail_incomplete.len() >= 2
            && b0 == 0xE3
            && (0x81..=0x83).contains(&tail_incomplete[1])
        {
            return true;
        }
        if norm_target == "English"
            && ((b0 == 0xEA && tail_incomplete.len() >= 2 && tail_incomplete[1] >= 0xB0)
                || (0xEB..=0xEC).contains(&b0)
                || (b0 == 0xED && tail_incomplete.len() >= 2 && tail_incomplete[1] <= 0x9E))
        {
            return true;
        }
    }

    for ch in valid_str.chars() {
        if ('\u{0400}'..='\u{04FF}').contains(&ch) && !src_has_cyrillic {
            return true;
        }
        if ('\u{0600}'..='\u{06FF}').contains(&ch) && !src_has_arabic {
            return true;
        }
        if ('\u{0E00}'..='\u{0E7F}').contains(&ch) && !src_has_thai {
            return true;
        }
        if norm_target == "English" && ('\u{AC00}'..='\u{D7A3}').contains(&ch) {
            return true;
        }
    }
    if norm_target == "Korean" {
        if valid_str.chars().any(|ch| {
            ('\u{3040}'..='\u{30FA}').contains(&ch)
                || ('\u{30FC}'..='\u{30FF}').contains(&ch)
                || ('\u{FF65}'..='\u{FF9F}').contains(&ch)
        }) {
            return true;
        }
        if output_tail_forms_ko_latin_hybrid(existing_output, valid_str) {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn sample_valid_utf8_token(
    ctx: &llama_cpp_2::context::LlamaContext<'_>,
    model: &LlamaModel,
    sampler: &mut LlamaSampler,
    logit_idx: i32,
    pending_utf8: &[u8],
    piece_buf: &mut Vec<u8>,
    existing_output: &str,
    enforce_clean_script: bool,
    norm_target: &str,
    src_has_cyrillic: bool,
    src_has_arabic: bool,
    src_has_thai: bool,
) -> (LlamaToken, Option<LlamaToken>) {
    let vocab = model.vocab();
    let token = sampler.sample(ctx, logit_idx);
    if vocab.is_eog(token) {
        return (token, None);
    }
    piece_buf.clear();
    let _ = vocab.token_to_piece_into(token, piece_buf, false, None);
    let is_bad = |buf: &[u8]| {
        piece_produces_utf8_error(pending_utf8, buf)
            || (enforce_clean_script
                && piece_violates_clean_step_script(
                    pending_utf8,
                    buf,
                    existing_output,
                    norm_target,
                    src_has_cyrillic,
                    src_has_arabic,
                    src_has_thai,
                ))
    };
    if !is_bad(piece_buf) {
        sampler.accept(token);
        return (token, None);
    }
    let first_bad = token;
    let first_bad_utf8 = piece_produces_utf8_error(pending_utf8, piece_buf).then_some(first_bad);
    let n_vocab = vocab.n_tokens();
    let mut step_banned = vec![first_bad];
    for _ in 0..24 {
        let mut data_array = ctx.token_data_array_ith(logit_idx);
        let biases: Vec<LlamaLogitBias> = step_banned
            .iter()
            .map(|&t| LlamaLogitBias::new(t, -10_000.0))
            .collect();
        let mut bias_sampler = LlamaSampler::logit_bias(n_vocab, &biases);
        bias_sampler.apply(&mut data_array);
        let alt = data_array.sample_token_greedy();
        if vocab.is_eog(alt) {
            sampler.accept(alt);
            return (alt, first_bad_utf8);
        }
        piece_buf.clear();
        let _ = vocab.token_to_piece_into(alt, piece_buf, false, None);
        if !is_bad(piece_buf) {
            sampler.accept(alt);
            return (alt, first_bad_utf8);
        }
        if !step_banned.contains(&alt) {
            step_banned.push(alt);
        } else {
            break;
        }
    }
    sampler.accept(token);
    piece_buf.clear();
    let _ = vocab.token_to_piece_into(token, piece_buf, false, None);
    (token, first_bad_utf8)
}

fn find_unparenthesized_hanzi_glitch_chars(candidate: &str) -> Vec<char> {
    let mut bad = Vec::new();
    let mut run = Vec::new();
    let mut in_bt = false;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let flush_run = |run: &mut Vec<char>, bad: &mut Vec<char>| {
        if run.len() >= 2 {
            for &ch in run.iter() {
                if !bad.contains(&ch) {
                    bad.push(ch);
                }
            }
        }
        run.clear();
    };
    for ch in candidate.chars() {
        if ch == '`' {
            flush_run(&mut run, &mut bad);
            in_bt = !in_bt;
            continue;
        }
        if in_bt {
            continue;
        }
        match ch {
            '(' | '（' => {
                flush_run(&mut run, &mut bad);
                paren_depth += 1;
                continue;
            }
            ')' | '）' => {
                flush_run(&mut run, &mut bad);
                paren_depth = paren_depth.saturating_sub(1);
                continue;
            }
            '[' => {
                flush_run(&mut run, &mut bad);
                bracket_depth += 1;
                continue;
            }
            ']' => {
                flush_run(&mut run, &mut bad);
                bracket_depth = bracket_depth.saturating_sub(1);
                continue;
            }
            _ => {}
        }
        if paren_depth == 0
            && bracket_depth == 0
            && (('\u{4E00}'..='\u{9FFF}').contains(&ch) || ('\u{3400}'..='\u{4DBF}').contains(&ch))
        {
            run.push(ch);
        } else {
            flush_run(&mut run, &mut bad);
        }
    }
    flush_run(&mut run, &mut bad);
    bad
}

fn collect_script_glitch_ban_tokens(
    model: &LlamaModel,
    source_text: &str,
    candidate: &str,
    norm_target: &str,
) -> Vec<LlamaToken> {
    let mut bad_chars: Vec<char> = Vec::new();
    let mut bad_hybrid_tails: Vec<String> = Vec::new();
    let push_unique = |list: &mut Vec<char>, ch: char| {
        if !list.contains(&ch) {
            list.push(ch);
        }
    };
    if norm_target == "Korean" {
        let src_has_hanzi = has_hanzi_chars(source_text);
        let chars: Vec<char> = candidate.chars().collect();
        for (idx, &ch) in chars.iter().enumerate() {
            if ('\u{3040}'..='\u{30FA}').contains(&ch)
                || ('\u{30FC}'..='\u{30FF}').contains(&ch)
                || ('\u{FF65}'..='\u{FF9F}').contains(&ch)
            {
                push_unique(&mut bad_chars, ch);
            } else if ('\u{4E00}'..='\u{9FFF}').contains(&ch)
                || ('\u{3400}'..='\u{4DBF}').contains(&ch)
            {
                let adj_hangul = (idx > 0 && ('\u{AC00}'..='\u{D7A3}').contains(&chars[idx - 1]))
                    || (idx + 1 < chars.len()
                        && ('\u{AC00}'..='\u{D7A3}').contains(&chars[idx + 1]));
                if !src_has_hanzi || adj_hangul {
                    push_unique(&mut bad_chars, ch);
                }
            }
        }
        for ch in find_unparenthesized_hanzi_glitch_chars(candidate) {
            push_unique(&mut bad_chars, ch);
        }
        let clean_for_hybrid = unwrap_inline_markers_for_shortcut(
            &strip_urls_and_marker_ids_for_numbers(candidate),
        );
        let src_lower_words: std::collections::HashSet<String> = source_text
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(|w| w.to_ascii_lowercase())
            .collect();
        for raw_tok in clean_for_hybrid.split_whitespace() {
            if raw_tok.contains('`') || raw_tok.contains("[[") {
                continue;
            }
            let tok = raw_tok.trim_matches(|c: char| !c.is_alphanumeric());
            if tok.is_empty()
                || tok
                    .chars()
                    .any(|c| c.is_ascii_digit() || matches!(c, '/' | '@' | '_' | '.'))
            {
                continue;
            }
            let tchars: Vec<char> = tok.chars().collect();
            let mut k = 0usize;
            while k < tchars.len() {
                if ('\u{AC00}'..='\u{D7A3}').contains(&tchars[k])
                    && k + 2 < tchars.len()
                    && tchars[k + 1].is_ascii_lowercase()
                    && tchars[k + 2].is_ascii_lowercase()
                {
                    let start_tail = k + 1;
                    let mut end_tail = start_tail;
                    while end_tail < tchars.len() && tchars[end_tail].is_ascii_lowercase() {
                        end_tail += 1;
                    }
                    let tail: String = tchars[start_tail..end_tail].iter().collect();
                    if tail.len() >= 2 && !bad_hybrid_tails.contains(&tail) {
                        bad_hybrid_tails.push(tail);
                    }
                    k = end_tail;
                    continue;
                }
                if tchars[k].is_ascii_lowercase() {
                    let start = k;
                    while k < tchars.len() && tchars[k].is_ascii_lowercase() {
                        k += 1;
                    }
                    if start == 0
                        && k - start >= 2
                        && k < tchars.len()
                        && ('\u{AC00}'..='\u{D7A3}').contains(&tchars[k])
                    {
                        let prefix: String = tchars[start..k].iter().collect();
                        let tail: String = tchars[k..].iter().collect();
                        let is_ko_particle = [
                            "은", "는", "이", "가", "을", "를", "의", "에", "로", "으로",
                            "과", "와", "도", "만", "라", "다", "야", "랑", "이랑",
                            "까지", "부터", "처럼", "보다", "이나", "나", "서", "께",
                        ]
                        .iter()
                        .any(|p| tail == *p || tail.starts_with(p));
                        if !is_ko_particle
                            && !src_lower_words.contains(&prefix)
                            && !bad_hybrid_tails.contains(&prefix)
                        {
                            bad_hybrid_tails.push(prefix);
                        }
                    }
                    continue;
                }
                k += 1;
            }
        }
    } else if norm_target == "English" {
        for ch in candidate.chars() {
            if ('\u{AC00}'..='\u{D7A3}').contains(&ch) {
                push_unique(&mut bad_chars, ch);
            }
        }
    } else if norm_target == "Japanese" {
        let src_has_hangul = source_text.chars().any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c));
        if !src_has_hangul {
            for ch in candidate.chars() {
                if ('\u{AC00}'..='\u{D7A3}').contains(&ch) {
                    push_unique(&mut bad_chars, ch);
                }
            }
        }
    } else if matches!(norm_target, "Chinese" | "Traditional Chinese") {
        let src_has_hangul = source_text.chars().any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c));
        let src_has_kana = source_text
            .chars()
            .any(|c| ('\u{3040}'..='\u{30FF}').contains(&c) || ('\u{FF65}'..='\u{FF9F}').contains(&c));
        for ch in candidate.chars() {
            if (!src_has_hangul && ('\u{AC00}'..='\u{D7A3}').contains(&ch))
                || (!src_has_kana
                    && (('\u{3040}'..='\u{30FF}').contains(&ch)
                        || ('\u{FF65}'..='\u{FF9F}').contains(&ch)))
            {
                push_unique(&mut bad_chars, ch);
            }
        }
    }
    if bad_chars.is_empty() && bad_hybrid_tails.is_empty() {
        return Vec::new();
    }
    let vocab = model.vocab();
    let n_vocab = vocab.n_tokens();
    let mut out = Vec::new();
    let mut buf = Vec::with_capacity(32);
    for id in 0..n_vocab {
        buf.clear();
        let tok = LlamaToken(id);
        let _ = vocab.token_to_piece_into(tok, &mut buf, false, None);
        if let Ok(piece) = std::str::from_utf8(&buf) {
            let char_hit = !bad_chars.is_empty() && piece.chars().any(|c| bad_chars.contains(&c));
            let hybrid_hit = !bad_hybrid_tails.is_empty()
                && bad_hybrid_tails.iter().any(|suf| {
                    piece == suf
                        || (piece
                            .chars()
                            .next()
                            .is_some_and(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c))
                            && piece.ends_with(suf.as_str()))
                });
            if char_hit || hybrid_hit {
                out.push(tok);
                if out.len() >= 512 {
                    break;
                }
            }
        }
    }
    out
}

fn collect_untranslated_residue_ban_tokens(
    model: &LlamaModel,
    source_text: &str,
    candidate: &str,
    norm_target: &str,
) -> Vec<LlamaToken> {
    if !matches!(
        norm_target,
        "Korean" | "Japanese" | "Chinese" | "Traditional Chinese"
    ) || norm_target == "English"
        || has_cjk_or_kana(source_text)
    {
        return Vec::new();
    }
    let clean_src_prose = strip_parenthetical_metadata_for_audit(
        &strip_urls_and_marker_ids_for_numbers(&strip_backtick_and_prefix_for_residue(source_text)),
    );
    let clean_cand = unwrap_inline_markers_for_shortcut(&strip_urls_and_marker_ids_for_numbers(
        &strip_backtick_and_prefix_for_residue(candidate),
    ));
    let track_ascii_dq = clean_cand.chars().filter(|&c| c == '"').count() % 2 == 0;
    let mut unquoted = String::with_capacity(clean_cand.len());
    let mut in_ascii_dq = false;
    let mut dq_depth = 0usize;
    let mut sq_depth = 0usize;
    let mut paren_depth = 0usize;
    for ch in clean_cand.chars() {
        match ch {
            '"' if track_ascii_dq => in_ascii_dq = !in_ascii_dq,
            '“' | '「' => dq_depth += 1,
            '”' | '」' => dq_depth = dq_depth.saturating_sub(1),
            '‘' | '『' | '《' => sq_depth += 1,
            '’' | '』' | '》' => sq_depth = sq_depth.saturating_sub(1),
            '(' | '（' => paren_depth += 1,
            ')' | '）' => paren_depth = paren_depth.saturating_sub(1),
            _ if !in_ascii_dq && dq_depth == 0 && sq_depth == 0 && paren_depth == 0 => {
                unquoted.push(ch);
            }
            _ => {}
        }
    }
    let src_lower = clean_src_prose.to_ascii_lowercase();
    let has_target_script = match norm_target {
        "Korean" => unquoted.chars().any(|c| ('가'..='힣').contains(&c)),
        "Japanese" => unquoted
            .chars()
            .any(|c| ('\u{3040}'..='\u{30FF}').contains(&c) || ('\u{4E00}'..='\u{9FFF}').contains(&c)),
        _ => has_hanzi_chars(&unquoted),
    };
    let mut bad_words: Vec<String> = Vec::new();
    let mut lower_streak: Vec<String> = Vec::new();
    for raw_tok in unquoted.split_whitespace() {
        if raw_tok.contains("[[")
            || raw_tok
                .chars()
                .any(|c| c.is_ascii_digit() || matches!(c, '@' | '/' | '.' | '_' | ':'))
        {
            lower_streak.clear();
            continue;
        }
        let tok = raw_tok.trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
        let valid_lower = tok.len() >= 3
            && tok.chars().all(|c| c.is_ascii_lowercase() || c == '-')
            && tok.chars().any(|c| c.is_ascii_lowercase())
            && !tok.contains("--");
        if valid_lower && src_lower.contains(tok) {
            if !has_target_script && !bad_words.contains(&tok.to_string()) {
                bad_words.push(tok.to_string());
            }
            lower_streak.push(tok.to_string());
            if lower_streak.len() >= 2 {
                let a = &lower_streak[lower_streak.len() - 2];
                let b = &lower_streak[lower_streak.len() - 1];
                let phrase = format!("{a} {b}");
                if src_lower.contains(&phrase) {
                    for w in [a, b] {
                        if !bad_words.contains(w) {
                            bad_words.push(w.clone());
                        }
                    }
                }
            }
            if bad_words.len() >= 6 {
                break;
            }
        } else {
            lower_streak.clear();
        }
    }
    if bad_words.is_empty() {
        return Vec::new();
    }
    let vocab = model.vocab();
    let n_vocab = vocab.n_tokens();
    let mut out = Vec::new();
    let mut buf = Vec::with_capacity(32);
    for id in 0..n_vocab {
        buf.clear();
        let tok = LlamaToken(id);
        let _ = vocab.token_to_piece_into(tok, &mut buf, false, None);
        if let Ok(piece) = std::str::from_utf8(&buf) {
            let trimmed = piece.strip_prefix(' ').unwrap_or(piece);
            if bad_words.iter().any(|w| trimmed.eq_ignore_ascii_case(w)) {
                out.push(tok);
                if out.len() >= 128 {
                    break;
                }
            }
        }
    }
    out
}

fn collect_repeated_line_ban_tokens(
    model: &LlamaModel,
    source_text: &str,
    candidate: &str,
    norm_target: &str,
) -> Vec<LlamaToken> {
    let mut duplicated_spans: Vec<String> = Vec::new();
    let cand_no_bt = strip_backtick_and_prefix_for_residue(candidate);
    let mut seen_clauses: Vec<String> = Vec::new();
    for raw_clause in cand_no_bt.split(['.', '!', '?', '。', '\n']) {
        let trimmed_q = raw_clause.trim().trim_matches(|c: char| {
            matches!(c, '"' | '“' | '”' | '‘' | '’' | '「' | '」' | '『' | '』')
        });
        let clause = trimmed_q.split_whitespace().collect::<Vec<_>>().join(" ");
        if clause.chars().count() < 14 {
            continue;
        }
        if seen_clauses.contains(&clause) && !source_text.contains(&clause) {
            if !duplicated_spans.contains(&clause) {
                duplicated_spans.push(clause.clone());
            }
        } else {
            seen_clauses.push(clause);
        }
    }
    let src_lines_norm: Vec<String> = source_text
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect();
    let mut seen_lines: Vec<String> = Vec::new();
    for raw_line in candidate.lines() {
        let line = raw_line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.chars().count() < 10 {
            continue;
        }
        if seen_lines.contains(&line) {
            let src_line_dups = src_lines_norm
                .iter()
                .filter(|sl| sl.eq_ignore_ascii_case(&line))
                .count();
            if src_line_dups < 2 && !duplicated_spans.contains(&line) {
                duplicated_spans.push(line.clone());
            }
        } else {
            seen_lines.push(line);
        }
    }
    if duplicated_spans.is_empty() {
        return Vec::new();
    }

    let src_lower = source_text.to_ascii_lowercase();
    let mut distinctive: Vec<String> = Vec::new();
    for span in &duplicated_spans {
        if matches!(norm_target, "Korean") {
            for raw_tok in span.split_whitespace() {
                if raw_tok.contains("[[") || raw_tok.contains('`') {
                    continue;
                }
                let clean = raw_tok.trim_matches(|c: char| {
                    matches!(
                        c,
                        '`' | '\''
                            | '"'
                            | '“'
                            | '”'
                            | '‘'
                            | '’'
                            | '('
                            | ')'
                            | '['
                            | ']'
                            | '{'
                            | '}'
                            | ':'
                            | ';'
                            | ','
                            | '.'
                            | '!'
                            | '?'
                            | '-'
                    )
                });
                let hangul_cnt = clean.chars().filter(|c| ('\u{AC00}'..='\u{D7A3}').contains(c)).count();
                if hangul_cnt >= 2
                    && !source_text.contains(clean)
                    && !distinctive.contains(&clean.to_string())
                {
                    distinctive.push(clean.to_string());
                }
            }
        } else if matches!(norm_target, "Japanese" | "Chinese" | "Traditional Chinese") {
            let mut run = String::new();
            let push_run = |r: &mut String, out: &mut Vec<String>| {
                if r.chars().count() >= 2 && !source_text.contains(r.as_str()) && !out.contains(r) {
                    out.push(r.clone());
                }
                r.clear();
            };
            for ch in span.chars() {
                if ('\u{3040}'..='\u{30FF}').contains(&ch)
                    || ('\u{4E00}'..='\u{9FFF}').contains(&ch)
                {
                    run.push(ch);
                } else {
                    push_run(&mut run, &mut distinctive);
                }
            }
            push_run(&mut run, &mut distinctive);
        } else {
            for raw_tok in span.split_whitespace() {
                let clean = raw_tok.trim_matches(|c: char| !c.is_ascii_alphanumeric());
                if clean.len() >= 4
                    && clean.chars().all(|c| c.is_ascii_alphabetic())
                    && !src_lower.contains(&clean.to_ascii_lowercase())
                    && !distinctive.contains(&clean.to_string())
                {
                    distinctive.push(clean.to_string());
                }
            }
        }
    }
    if distinctive.is_empty() {
        return Vec::new();
    }
    distinctive.sort_by(|a, b| b.chars().count().cmp(&a.chars().count()));
    distinctive.truncate(4);

    let vocab = model.vocab();
    let n_vocab = vocab.n_tokens();
    let mut exact_or_long: Vec<LlamaToken> = Vec::new();
    let mut short_stem: Vec<LlamaToken> = Vec::new();
    let mut buf = Vec::with_capacity(32);
    for id in 0..n_vocab {
        buf.clear();
        let tok = LlamaToken(id);
        let _ = vocab.token_to_piece_into(tok, &mut buf, false, None);
        if let Ok(piece) = std::str::from_utf8(&buf) {
            let trimmed = piece.strip_prefix(' ').unwrap_or(piece);
            let t_chars = trimmed.chars().count();
            if t_chars < 2 {
                continue;
            }
            let long_hit = distinctive.iter().any(|w| {
                if norm_target == "English" {
                    trimmed.eq_ignore_ascii_case(w)
                } else {
                    trimmed == w || (w.starts_with(trimmed) && t_chars >= 3)
                }
            });
            if long_hit {
                exact_or_long.push(tok);
                if exact_or_long.len() >= 128 {
                    break;
                }
            } else if norm_target != "English"
                && distinctive.iter().any(|w| w.starts_with(trimmed) && t_chars == 2)
                && short_stem.len() < 48
            {
                short_stem.push(tok);
            }
        }
    }
    if !exact_or_long.is_empty() {
        exact_or_long
    } else {
        short_stem
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ConfidenceSummary {
    pub avg_logprob: f32,
    pub min_win4_logprob: f32,
    pub token_count: u32,
}

impl ConfidenceSummary {
    pub fn is_low_confidence(self, source_chars: usize) -> bool {
        source_chars >= 24
            && self.token_count >= 12
            && (self.avg_logprob < -0.19 || self.min_win4_logprob < -0.98)
    }

    pub fn quality_score(self) -> f32 {
        self.avg_logprob + 0.30 * self.min_win4_logprob
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutputQualityReport {
    pub script_glitch: bool,
    pub marker_or_numeric_loss: bool,
    pub korean_grammar_or_register_defect: bool,
    pub repetition_or_truncation: bool,
    pub untranslated_prose_residue: bool,
}

impl OutputQualityReport {
    pub fn defect_count(self) -> u8 {
        (self.script_glitch as u8) * 3
            + (self.marker_or_numeric_loss as u8) * 2
            + (self.korean_grammar_or_register_defect as u8) * 2
            + (self.repetition_or_truncation as u8) * 2
            + (self.untranslated_prose_residue as u8) * 2
    }

    pub fn has_any_defect(self) -> bool {
        self.defect_count() > 0
    }
}

fn has_hanzi_chars(text: &str) -> bool {
    text.chars()
        .any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c))
}

fn has_orphan_lowercase_ascii_word(source_text: &str, candidate: &str) -> bool {
    let clean_cand = strip_urls_and_marker_ids_for_numbers(candidate);
    let src_lower = source_text.to_ascii_lowercase();
    let chars: Vec<char> = clean_cand.chars().collect();
    let mut i = 0usize;
    let mut in_backticks = false;
    while i < chars.len() {
        if chars[i] == '`' {
            in_backticks = !in_backticks;
            i += 1;
            continue;
        }
        if in_backticks || !chars[i].is_ascii_alphanumeric() {
            i += 1;
            continue;
        }
        let prev_sep = i > 0 && matches!(chars[i - 1], '-' | '_' | '.' | '/' | '@' | ':');
        let mut j = i;
        while j < chars.len() && chars[j].is_ascii_alphanumeric() {
            j += 1;
        }
        let next_sep = j < chars.len() && matches!(chars[j], '-' | '_' | '.' | '/' | '@');
        if !prev_sep && !next_sep && (j - i) >= 4 {
            let slice = &chars[i..j];
            if slice.iter().all(|c| c.is_ascii_lowercase()) {
                let word: String = slice.iter().collect();
                if !src_lower.contains(&word) {
                    return true;
                }
            }
        }
        i = j;
    }
    false
}

pub fn has_unexpected_script_glitch(source_text: &str, candidate: &str, norm_target: &str) -> bool {
    if candidate.contains('\u{FFFD}') {
        return true;
    }
    let src_has_cyrillic = source_text.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c));
    let src_has_arabic = source_text.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c));
    let src_has_thai = source_text.chars().any(|c| ('\u{0E00}'..='\u{0E7F}').contains(&c));
    for ch in candidate.chars() {
        if ('\u{0400}'..='\u{04FF}').contains(&ch) && !src_has_cyrillic {
            return true;
        }
        if ('\u{0600}'..='\u{06FF}').contains(&ch) && !src_has_arabic {
            return true;
        }
        if ('\u{0E00}'..='\u{0E7F}').contains(&ch) && !src_has_thai {
            return true;
        }
    }

    if matches!(
        norm_target,
        "Korean" | "Japanese" | "Chinese" | "Traditional Chinese"
    ) && has_orphan_lowercase_ascii_word(source_text, candidate)
    {
        return true;
    }

    if norm_target == "Korean" {
        let src_has_hanzi = has_hanzi_chars(source_text);
        let chars: Vec<char> = candidate.chars().collect();
        for (idx, &ch) in chars.iter().enumerate() {
            if ('\u{3040}'..='\u{30FA}').contains(&ch)
                || ('\u{30FC}'..='\u{30FF}').contains(&ch)
                || ('\u{FF65}'..='\u{FF9F}').contains(&ch)
            {
                return true;
            }
            if ('\u{4E00}'..='\u{9FFF}').contains(&ch) || ('\u{3400}'..='\u{4DBF}').contains(&ch) {
                let adj_hangul = (idx > 0 && ('\u{AC00}'..='\u{D7A3}').contains(&chars[idx - 1]))
                    || (idx + 1 < chars.len()
                        && ('\u{AC00}'..='\u{D7A3}').contains(&chars[idx + 1]));
                if !src_has_hanzi || adj_hangul {
                    return true;
                }
            }
        }
        // Catch broken Hangul+Latin transliteration hybrids (e.g. `메르크le`, `오픈wheel`, `dot파일`).
        let clean_for_hybrid = unwrap_inline_markers_for_shortcut(
            &strip_urls_and_marker_ids_for_numbers(candidate),
        );
        let src_lower_words: std::collections::HashSet<String> = source_text
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(|w| w.to_ascii_lowercase())
            .collect();
        for raw_tok in clean_for_hybrid.split_whitespace() {
            if raw_tok.contains('`') || raw_tok.contains("[[") {
                continue;
            }
            let tok = raw_tok.trim_matches(|c: char| !c.is_alphanumeric());
            if tok.is_empty()
                || tok
                    .chars()
                    .any(|c| c.is_ascii_digit() || matches!(c, '/' | '@' | '_' | '.'))
            {
                continue;
            }
            let tchars: Vec<char> = tok.chars().collect();
            let mut k = 0usize;
            while k < tchars.len() {
                if ('\u{AC00}'..='\u{D7A3}').contains(&tchars[k])
                    && k + 2 < tchars.len()
                    && tchars[k + 1].is_ascii_lowercase()
                    && tchars[k + 2].is_ascii_lowercase()
                {
                    return true;
                }
                if tchars[k].is_ascii_lowercase() {
                    let start = k;
                    while k < tchars.len() && tchars[k].is_ascii_lowercase() {
                        k += 1;
                    }
                    if start == 0
                        && k - start >= 2
                        && k < tchars.len()
                        && ('\u{AC00}'..='\u{D7A3}').contains(&tchars[k])
                    {
                        let prefix: String = tchars[start..k].iter().collect();
                        let tail: String = tchars[k..].iter().collect();
                        let is_ko_particle = [
                            "은", "는", "이", "가", "을", "를", "의", "에", "로", "으로",
                            "과", "와", "도", "만", "라", "다", "야", "랑", "이랑",
                            "까지", "부터", "처럼", "보다", "이나", "나", "서", "께",
                        ]
                        .iter()
                        .any(|p| tail == *p || tail.starts_with(p));
                        if !is_ko_particle && !src_lower_words.contains(&prefix) {
                            return true;
                        }
                    }
                    continue;
                }
                k += 1;
            }
        }
        if !find_unparenthesized_hanzi_glitch_chars(candidate).is_empty() {
            return true;
        }
    } else if norm_target == "English" {
        if candidate.chars().any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c)) {
            return true;
        }
    } else if norm_target == "Japanese" {
        let src_has_hangul = source_text.chars().any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c));
        if !src_has_hangul && candidate.chars().any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c)) {
            return true;
        }
        let chars: Vec<char> = candidate.chars().collect();
        let mut i = 0usize;
        while i + 3 < chars.len() {
            if ('\u{30A0}'..='\u{30FF}').contains(&chars[i]) && chars[i + 1].is_ascii_uppercase() {
                let mut j = i + 1;
                while j < chars.len() && chars[j].is_ascii_uppercase() {
                    j += 1;
                }
                if j - (i + 1) >= 2 && j < chars.len() && ('\u{30A0}'..='\u{30FF}').contains(&chars[j]) {
                    let slice: String = chars[i + 1..j].iter().collect();
                    if !source_text.contains(&slice) {
                        return true;
                    }
                }
            }
            i += 1;
        }
    } else if matches!(norm_target, "Chinese" | "Traditional Chinese") {
        let src_has_hangul = source_text.chars().any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c));
        let src_has_kana = source_text
            .chars()
            .any(|c| ('\u{3040}'..='\u{30FF}').contains(&c) || ('\u{FF65}'..='\u{FF9F}').contains(&c));
        for ch in candidate.chars() {
            if ('\u{AC00}'..='\u{D7A3}').contains(&ch) && !src_has_hangul {
                return true;
            }
            if (('\u{3040}'..='\u{30FF}').contains(&ch) || ('\u{FF65}'..='\u{FF9F}').contains(&ch))
                && !src_has_kana
            {
                return true;
            }
        }
    }
    false
}

fn strip_urls_and_marker_ids_for_numbers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        if rest.starts_with("http://") || rest.starts_with("https://") {
            let end = rest
                .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '"' | '\'' | '>' | '」' | '』'))
                .unwrap_or(rest.len());
            out.push(' ');
            rest = &rest[end..];
            continue;
        }
        if rest.starts_with("[[") {
            if let Some(pipe) = rest[2..].find('|') {
                let id_part = &rest[2..2 + pipe];
                if !id_part.is_empty() && id_part.chars().all(|c| c.is_ascii_digit()) {
                    out.push(' ');
                    rest = &rest[2 + pipe + 1..];
                    continue;
                }
            }
            if let Some(img_end) = rest[2..].find("]]") {
                let inner = &rest[2..2 + img_end];
                if inner.starts_with("img") {
                    out.push(' ');
                    rest = &rest[2 + img_end + 2..];
                    continue;
                }
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

pub fn has_numeric_or_marker_loss(source_text: &str, candidate: &str) -> bool {
    // 1. Check inline markers `[[N|...]]` and `[[imgN]]`
    let mut scan = source_text;
    while let Some(start) = scan.find("[[") {
        let after = &scan[start + 2..];
        if let Some(end) = find_matching_double_bracket_close(after) {
            let inner = &after[..end];
            if let Some((id_str, _)) = inner.split_once('|') {
                let id_t = id_str.trim();
                if !id_t.is_empty() && id_t.chars().all(|c| c.is_ascii_digit()) {
                    let needle = format!("[[{id_t}|");
                    if !candidate.contains(&needle) {
                        return true;
                    }
                }
            } else if inner.starts_with("img") {
                let token = format!("[[{inner}]]");
                if !candidate.contains(&token) {
                    return true;
                }
            }
            scan = &after[end + 2..];
        } else {
            break;
        }
    }

    // 2. Check key multi-digit / decimal numeric literals outside markers & URLs
    let clean_src = strip_urls_and_marker_ids_for_numbers(source_text);
    let cand_flat: String = strip_urls_and_marker_ids_for_numbers(candidate)
        .chars()
        .filter(|&c| c != ',')
        .collect();
    let bytes = clean_src.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            let mut end = i;
            while end < bytes.len()
                && (bytes[end].is_ascii_digit()
                    || ((bytes[end] == b'.' || bytes[end] == b',')
                        && end + 1 < bytes.len()
                        && bytes[end + 1].is_ascii_digit()))
            {
                end += 1;
            }
            let raw_tok = &clean_src[start..end];
            let norm_tok: String = raw_tok.chars().filter(|&c| c != ',').collect();
            let digit_len = norm_tok.chars().filter(|c| c.is_ascii_digit()).count();
            if digit_len >= 2 || norm_tok.contains('.') {
                if !cand_flat.contains(&norm_tok) {
                    let tail_lower = clean_src[end..].trim_start().to_ascii_lowercase();
                    let scaled_ok = if let Ok(val) = norm_tok.parse::<f64>() {
                        if tail_lower.starts_with("billion") {
                            let eok = (val * 10.0).round() as u64;
                            cand_flat.contains(&format!("{eok}억"))
                                || cand_flat.contains(&format!("{eok} 억"))
                        } else if tail_lower.starts_with("million") {
                            let man = (val * 100.0).round() as u64;
                            cand_flat.contains(&format!("{man}만"))
                        } else if !norm_tok.contains('.')
                            && let Ok(n_int) = norm_tok.parse::<u64>()
                        {
                            (n_int >= 10_000
                                && n_int % 10_000 == 0
                                && (cand_flat.contains(&format!("{}만", n_int / 10_000))
                                    || cand_flat.contains(&format!("{} 만", n_int / 10_000))
                                    || cand_flat.contains(&format!("{}万", n_int / 10_000))))
                                || (n_int >= 1_000_000
                                    && n_int % 1_000_000 == 0
                                    && cand_flat.contains(&format!("{}백만", n_int / 1_000_000)))
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !scaled_ok {
                        return true;
                    }
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }
    false
}

fn strip_double_and_single_quotes_for_audit(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_dq = false;
    let mut in_sq = false;
    for ch in text.chars() {
        match ch {
            '“' | '「' => {
                in_dq = true;
            }
            '”' | '」' => {
                in_dq = false;
            }
            '‘' | '『' => {
                in_sq = true;
            }
            '’' | '』' => {
                in_sq = false;
            }
            _ if !in_dq && !in_sq => out.push(ch),
            _ => {}
        }
    }
    out
}

fn source_has_prohibition_or_request(source_text: &str) -> bool {
    if let Some((_, body)) = split_list_bullet_prefix(source_text) {
        let is_changelog_bullet = split_changelog_scope_prefix(body).is_some()
            || body.starts_with('[')
            || body.starts_with("\\[")
            || source_text.contains("(#")
            || source_text.contains("([#")
            || source_text.contains("/pull/")
            || source_text.contains("/issues/")
            || source_text.contains("/commit/");
        if is_changelog_bullet {
            return false;
        }
    }
    let src_lower = source_text.to_ascii_lowercase();
    [
        "please",
        "do not",
        "don't",
        "never use",
        "never do",
        "never run",
        "never call",
        "avoid ",
        "must not",
        "ください",
        "下さい",
        "请勿",
        "请不要",
        "请立即",
        "请重试",
        "请检查",
        "请确认",
        "請勿",
        "請不要",
        "請立即",
        "不要",
    ]
    .iter()
    .any(|cue| src_lower.contains(cue) || source_text.contains(cue))
}

fn is_short_ui_polite_notice(source_text: &str, candidate: &str, style: &str) -> bool {
    let max_chars = if source_has_prohibition_or_request(source_text) {
        420
    } else {
        240
    };
    if matches!(style.trim(), "novel" | "auto:novel" | "literal")
        || is_dialogue_segment(source_text)
        || source_text.chars().count() > max_chars
    {
        return false;
    }
    if let Some((_, body)) = split_list_bullet_prefix(source_text) {
        if split_changelog_scope_prefix(body).is_some()
            || source_text.contains("(#")
            || source_text.contains("/pull/")
            || source_text.contains("/issues/")
            || source_text.contains("/commit/")
        {
            return false;
        }
    }
    candidate.contains("하세요")
        || candidate.contains("해 보세요")
        || candidate.contains("해 주세요")
        || candidate.contains("주시기 바랍니다")
        || candidate.contains("마시기 바랍니다")
        || candidate.contains("마세요")
        || candidate.contains("하십시오")
        || candidate.contains("읽어보세요")
        || candidate.contains("시겠습니까")
        || candidate.contains("습니까?")
        || candidate.contains("신가요?")
        || candidate.contains("나요?")
        || candidate.contains("인가요?")
}

fn strip_parenthetical_metadata_for_audit(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '(' {
            let mut depth = 1usize;
            let mut j = i + 1;
            while j < chars.len() && depth > 0 {
                match chars[j] {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    '\n' => break,
                    _ => {}
                }
                j += 1;
            }
            if depth == 0 {
                let inner: String = chars[i + 1..j - 1].iter().collect();
                let inner_has_hangul = inner.chars().any(|c| ('가'..='힣').contains(&c));
                if !inner_has_hangul
                    || inner.contains("http://")
                    || inner.contains("https://")
                    || inner.contains('#')
                {
                    out.push(' ');
                    i = j;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

pub fn has_korean_grammar_or_register_defect(
    source_text: &str,
    candidate: &str,
    norm_target: &str,
) -> bool {
    has_korean_grammar_or_register_defect_with_style(source_text, candidate, norm_target, "auto")
}

pub fn has_korean_grammar_or_register_defect_with_style(
    source_text: &str,
    candidate: &str,
    norm_target: &str,
    style: &str,
) -> bool {
    if norm_target != "Korean" {
        return false;
    }
    for bad in [
        "길습니다",
        "멀습니다",
        "알습니다",
        "만들습니다",
        "열습니다",
        "살습니다",
        "팔습니다",
        "습닙니다",
        "합닙니다",
        "됩닙니다",
        "입닙니다",
        "랍닙니다",
        "삼할 수",
        "삼할 것",
        "삼할 때",
        "삼할 필요",
        " –는",
        " —는",
        " –은",
        " —은",
        " –가",
        " —가",
        " –이",
        " —이",
        " –를",
        " —를",
        " –을",
        " —을",
    ] {
        if candidate.contains(bad) {
            return true;
        }
    }
    if !is_dialogue_segment(source_text) {
        let src_has_prohibition_or_request = source_has_prohibition_or_request(source_text);
        let is_bullet = split_list_bullet_prefix(source_text).is_some();
        let is_ui_polite = style.trim() == "ui_polite"
            || (!is_bullet && is_short_ui_polite_notice(source_text, candidate, style));

        let src_quote_stats = |txt: &str| -> (usize, usize, usize) {
            let mut ascii_dq = 0usize;
            let mut open_dq = 0usize;
            let mut close_dq = 0usize;
            let mut in_bt = false;
            let chars: Vec<char> = txt.chars().collect();
            for (idx, &ch) in chars.iter().enumerate() {
                if ch == '`' {
                    in_bt = !in_bt;
                    continue;
                }
                if in_bt {
                    continue;
                }
                match ch {
                    '"' => {
                        let is_inch = idx > 0 && chars[idx - 1].is_ascii_digit();
                        if !is_inch {
                            ascii_dq += 1;
                        }
                    }
                    '“' => open_dq += 1,
                    '”' => close_dq += 1,
                    _ => {}
                }
            }
            (ascii_dq, open_dq, close_dq)
        };
        let (s_aq, s_oq, s_cq) = src_quote_stats(source_text);
        if s_aq % 2 == 0 && s_oq == s_cq {
            let clean_c_q = strip_urls_and_marker_ids_for_numbers(candidate);
            let (c_aq, c_oq, c_cq) = src_quote_stats(&clean_c_q);
            if c_aq % 2 != 0 || c_oq != c_cq {
                return true;
            }
        }

        let unquoted = strip_parenthetical_metadata_for_audit(
            &strip_double_and_single_quotes_for_audit(&strip_urls_and_marker_ids_for_numbers(
                candidate,
            )),
        );
        let mut plain_count = 0usize;
        let mut formal_count = 0usize;
        for part in unquoted.split(['.', '!', '?', '\n']) {
            let clean = part.trim().trim_end_matches([')', '…', ' ', '"', '\'']);
            let hangul_cnt = clean.chars().filter(|c| ('가'..='힣').contains(c)).count();
            if hangul_cnt < 5 {
                continue;
            }
            if !is_ui_polite
                && (is_bullet || !src_has_prohibition_or_request)
                && (clean.ends_with("마세요")
                    || clean.ends_with("하세요")
                    || clean.ends_with("세요")
                    || clean.ends_with("십시오"))
            {
                return true;
            }
            let is_b_nida = clean.strip_suffix("니다").is_some_and(|stem| {
                stem.chars().last().is_some_and(|c| {
                    let code = c as u32;
                    (0xAC00..=0xD7A3).contains(&code) && (code - 0xAC00) % 28 == 17
                })
            });
            if is_b_nida
                || clean.ends_with("습니다")
                || clean.ends_with("합니다")
                || clean.ends_with("입니다")
                || clean.ends_with("됩니다")
                || clean.ends_with("깁니다")
                || clean.ends_with("멉니다")
                || clean.ends_with("해요")
                || clean.ends_with("어요")
                || clean.ends_with("아요")
                || clean.ends_with("예요")
                || clean.ends_with("군요")
                || clean.ends_with("세요")
                || clean.ends_with("십시오")
                || clean.ends_with("죠")
                || clean.ends_with("지요")
            {
                formal_count += 1;
            } else if clean.ends_with('다') {
                plain_count += 1;
            }
        }
        if is_ui_polite {
            if plain_count >= 1 {
                return true;
            }
        } else {
            if is_bullet && !src_has_prohibition_or_request && formal_count >= 1 {
                return true;
            }
            if plain_count >= 1 && formal_count >= 1 {
                return true;
            }
        }
    }
    false
}

pub fn has_repetition_or_truncation(
    source_text: &str,
    candidate: &str,
    norm_target: &str,
) -> bool {
    let src_chars = source_text.trim().chars().count();
    let cand_chars = candidate.trim().chars().count();
    if src_chars >= 60 {
        let min_pct = if matches!(norm_target, "Chinese" | "Traditional Chinese") {
            10
        } else {
            14
        };
        if cand_chars * 100 < src_chars * min_pct {
            return true;
        }
    }
    let cand_no_bt = strip_backtick_and_prefix_for_residue(candidate);
    let mut seen: Vec<String> = Vec::new();
    for raw_clause in cand_no_bt.split(['.', '!', '?', '。', '\n']) {
        let trimmed_q = raw_clause.trim().trim_matches(|c: char| {
            matches!(c, '"' | '“' | '”' | '‘' | '’' | '「' | '」' | '『' | '』')
        });
        let clause = trimmed_q.split_whitespace().collect::<Vec<_>>().join(" ");
        if clause.chars().count() < 14 {
            continue;
        }
        if seen.contains(&clause) && !source_text.contains(&clause) {
            return true;
        }
        seen.push(clause);
    }
    let src_lines_norm: Vec<String> = source_text
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect();
    let mut seen_lines: Vec<String> = Vec::new();
    for raw_line in candidate.lines() {
        let line = raw_line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.chars().count() < 10 {
            continue;
        }
        if seen_lines.contains(&line) {
            let src_line_dups = src_lines_norm
                .iter()
                .filter(|sl| sl.eq_ignore_ascii_case(&line))
                .count();
            if src_line_dups < 2 {
                return true;
            }
        }
        seen_lines.push(line);
    }

    // Detect consecutive word stutters (`도쿄 도쿄`, `도쿄 도쿄도`, `the the`) outside quotes/markers.
    let unquoted = strip_double_and_single_quotes_for_audit(&strip_urls_and_marker_ids_for_numbers(candidate));
    let src_lower = source_text.to_ascii_lowercase();
    let words: Vec<&str> = unquoted.split_whitespace().collect();
    for pair in words.windows(2) {
        if pair[0].contains("[[") || pair[1].contains("[[") {
            continue;
        }
        let a = pair[0].trim_matches(|c: char| !c.is_alphanumeric());
        let b = pair[1].trim_matches(|c: char| !c.is_alphanumeric());
        let a_chars = a.chars().count();
        let b_chars = b.chars().count();
        if a_chars < 2 || b_chars < 2 {
            continue;
        }
        if a.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let a_lower = a.to_ascii_lowercase();
        let b_lower = b.to_ascii_lowercase();
        if a_lower == b_lower {
            let adj = format!("{a_lower} {b_lower}");
            if !src_lower.contains(&adj) {
                return true;
            }
        }
        if a.chars().all(|c| ('가'..='힣').contains(&c))
            && b.chars().all(|c| ('가'..='힣').contains(&c))
            && b_chars > a_chars
            && b_chars <= a_chars + 2
            && b.starts_with(a)
        {
            return true;
        }
    }

    false
}

fn strip_backtick_and_prefix_for_residue(text: &str) -> String {
    let trimmed = text.trim();
    let body = if let Some((_, b)) = split_list_bullet_prefix(trimmed) {
        if let Some((_, rest)) = split_changelog_scope_prefix(b) {
            rest
        } else {
            b
        }
    } else {
        trimmed
    };
    let mut out = String::with_capacity(body.len());
    let mut in_bt = false;
    for ch in body.chars() {
        if ch == '`' {
            in_bt = !in_bt;
            continue;
        }
        if !in_bt {
            out.push(ch);
        }
    }
    out
}

pub fn has_untranslated_prose_residue(
    source_text: &str,
    candidate: &str,
    norm_target: &str,
) -> bool {
    if norm_target == "English" || has_cjk_or_kana(source_text) {
        return false;
    }
    let clean_src_prose = strip_parenthetical_metadata_for_audit(
        &strip_urls_and_marker_ids_for_numbers(&strip_backtick_and_prefix_for_residue(source_text)),
    );
    let clean_cand = unwrap_inline_markers_for_shortcut(&strip_urls_and_marker_ids_for_numbers(
        &strip_backtick_and_prefix_for_residue(candidate),
    ));
    let track_ascii_dq = clean_cand.chars().filter(|&c| c == '"').count() % 2 == 0;
    let mut unquoted = String::with_capacity(clean_cand.len());
    let mut in_ascii_dq = false;
    let mut dq_depth = 0usize;
    let mut sq_depth = 0usize;
    let mut paren_depth = 0usize;
    for ch in clean_cand.chars() {
        match ch {
            '"' if track_ascii_dq => in_ascii_dq = !in_ascii_dq,
            '“' | '「' => dq_depth += 1,
            '”' | '」' => dq_depth = dq_depth.saturating_sub(1),
            '‘' | '『' | '《' => sq_depth += 1,
            '’' | '』' | '》' => sq_depth = sq_depth.saturating_sub(1),
            '(' | '（' => paren_depth += 1,
            ')' | '）' => paren_depth = paren_depth.saturating_sub(1),
            _ if !in_ascii_dq && dq_depth == 0 && sq_depth == 0 && paren_depth == 0 => {
                unquoted.push(ch);
            }
            _ => {}
        }
    }
    let src_lower = clean_src_prose.to_ascii_lowercase();
    let mut streak = Vec::new();
    for raw_tok in unquoted.split_whitespace() {
        let tok = raw_tok.trim_matches(|c: char| !c.is_ascii_alphabetic());
        let has_upper_only = !tok.is_empty() && tok.chars().all(|c| c.is_ascii_uppercase());
        if tok.len() >= 2 && tok.chars().all(|c| c.is_ascii_alphabetic()) && !has_upper_only {
            streak.push(tok.to_ascii_lowercase());
            if streak.len() >= 4 {
                let phrase = streak.join(" ");
                if src_lower.contains(&phrase) {
                    return true;
                }
            }
        } else {
            streak.clear();
        }
    }

    if matches!(
        norm_target,
        "Korean" | "Japanese" | "Chinese" | "Traditional Chinese"
    ) {
        // Zero target-script prose check: catches short untranslated bullets like `* bundle ViteTask client`.
        let has_target_script = match norm_target {
            "Korean" => unquoted.chars().any(|c| ('가'..='힣').contains(&c)),
            "Japanese" => unquoted.chars().any(|c| {
                ('\u{3040}'..='\u{30FF}').contains(&c)
                    || ('\u{4E00}'..='\u{9FFF}').contains(&c)
            }),
            _ => has_hanzi_chars(&unquoted),
        };
        if !has_target_script {
            let src_lower_words: Vec<String> = clean_src_prose
                .split_whitespace()
                .map(|t| t.trim_matches(|c: char| !c.is_ascii_alphabetic()))
                .filter(|t| {
                    t.len() >= 2
                        && t.chars().all(|c| c.is_ascii_alphabetic())
                        && t.chars().any(|c| c.is_ascii_lowercase())
                })
                .map(|t| t.to_ascii_lowercase())
                .collect();
            if src_lower_words.len() >= 2 {
                let cand_lower = unquoted.to_ascii_lowercase();
                if src_lower_words
                    .iter()
                    .any(|w| w.len() >= 3 && cand_lower.contains(w.as_str()))
                {
                    return true;
                }
            }
        }

        let mut lower_streak: Vec<String> = Vec::new();
        for raw_tok in unquoted.split_whitespace() {
            if raw_tok.contains("[[")
                || raw_tok
                    .chars()
                    .any(|c| c.is_ascii_digit() || matches!(c, '@' | '/' | '.' | '_' | ':'))
            {
                lower_streak.clear();
                continue;
            }
            let trimmed = raw_tok.trim_matches(|c: char| !c.is_alphanumeric());
            let ascii_end = trimmed
                .char_indices()
                .find(|&(_, c)| !c.is_ascii())
                .map(|(i, _)| i)
                .unwrap_or(trimmed.len());
            let tok = trimmed[..ascii_end].trim_matches('-');
            let ascii_letters = tok.chars().filter(|c| c.is_ascii_lowercase()).count();
            let valid_lower_prose = ascii_letters >= 3
                && !tok.contains("--")
                && tok.chars().all(|c| c.is_ascii_lowercase() || c == '-')
                && tok.split('-').all(|seg| !seg.is_empty());
            if valid_lower_prose {
                lower_streak.push(tok.to_string());
                if lower_streak.len() >= 2 {
                    let a = &lower_streak[lower_streak.len() - 2];
                    let b = &lower_streak[lower_streak.len() - 1];
                    let pair_letters = a.chars().filter(|c| c.is_ascii_lowercase()).count()
                        + b.chars().filter(|c| c.is_ascii_lowercase()).count();
                    if pair_letters >= 8 {
                        let phrase = format!("{a} {b}");
                        if src_lower.contains(&phrase) {
                            return true;
                        }
                    }
                }
            } else {
                lower_streak.clear();
            }
        }
    }

    false
}

pub fn evaluate_translation_quality(
    source_text: &str,
    candidate: &str,
    norm_target: &str,
    style: &str,
) -> OutputQualityReport {
    OutputQualityReport {
        script_glitch: has_unexpected_script_glitch(source_text, candidate, norm_target),
        marker_or_numeric_loss: has_numeric_or_marker_loss(source_text, candidate),
        korean_grammar_or_register_defect: has_korean_grammar_or_register_defect_with_style(
            source_text,
            candidate,
            norm_target,
            style,
        ),
        repetition_or_truncation: has_repetition_or_truncation(source_text, candidate, norm_target),
        untranslated_prose_residue: has_untranslated_prose_residue(
            source_text,
            candidate,
            norm_target,
        ),
    }
}

#[allow(dead_code)]
fn should_prefer_retry_candidate(
    source_text: &str,
    norm_target: &str,
    first: &str,
    first_conf: ConfidenceSummary,
    cand2: &str,
    cand2_conf: ConfidenceSummary,
) -> bool {
    let rep1 = evaluate_translation_quality(source_text, first, norm_target, "auto");
    should_prefer_retry_candidate_with_report(
        source_text,
        norm_target,
        "auto",
        first,
        first_conf,
        rep1,
        cand2,
        cand2_conf,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn should_prefer_retry_candidate_with_report(
    source_text: &str,
    norm_target: &str,
    style: &str,
    best_text: &str,
    best_conf: ConfidenceSummary,
    best_report: OutputQualityReport,
    cand_text: &str,
    cand_conf: ConfidenceSummary,
    is_stochastic_retry: bool,
) -> bool {
    if !is_sane_retry_candidate(source_text, cand_text, norm_target) {
        return false;
    }
    let _ = best_text;
    let cand_report = evaluate_translation_quality(source_text, cand_text, norm_target, style);
    let best_defects = best_report.defect_count();
    let cand_defects = cand_report.defect_count();
    if cand_defects < best_defects {
        return true;
    }
    if cand_defects > best_defects {
        return false;
    }
    if best_defects == 0 {
        let _ = is_stochastic_retry;
        let heavily_uncertain =
            best_conf.min_win4_logprob < -0.98 || best_conf.avg_logprob < -0.19;
        let threshold = if heavily_uncertain { 0.045 } else { 0.065 };
        return cand_conf.quality_score() > best_conf.quality_score() + threshold;
    }
    cand_conf.quality_score() > best_conf.quality_score() + 0.015
}

#[derive(Debug, Default)]
pub struct ConfidenceTracker {
    sum_logprob: f32,
    count: u32,
    win4: [f32; 4],
    min_win4: f32,
}

impl ConfidenceTracker {
    pub fn new() -> Self {
        Self {
            sum_logprob: 0.0,
            count: 0,
            win4: [0.0; 4],
            min_win4: 0.0,
        }
    }

    pub fn push(&mut self, log_prob: f32) {
        if !log_prob.is_finite() {
            return;
        }
        let lp = log_prob.min(0.0);
        self.sum_logprob += lp;
        self.win4[(self.count as usize) % 4] = lp;
        self.count += 1;
        if self.count >= 4 {
            let avg4 = self.win4.iter().sum::<f32>() * 0.25;
            if self.count == 4 || avg4 < self.min_win4 {
                self.min_win4 = avg4;
            }
        }
    }

    pub fn summary(&self) -> ConfidenceSummary {
        let avg_logprob = if self.count > 0 {
            self.sum_logprob / (self.count as f32)
        } else {
            0.0
        };
        let min_win4_logprob = if self.count >= 4 {
            self.min_win4
        } else {
            avg_logprob
        };
        ConfidenceSummary {
            avg_logprob,
            min_win4_logprob,
            token_count: self.count,
        }
    }
}

pub fn token_log_prob(logits: &[f32], chosen: llama_cpp_2::token::LlamaToken) -> f32 {
    let idx = chosen.0;
    if idx < 0 || (idx as usize) >= logits.len() {
        return 0.0;
    }
    let chosen_logit = logits[idx as usize];
    if !chosen_logit.is_finite() {
        return 0.0;
    }
    let mut max_logit = f32::NEG_INFINITY;
    for &x in logits {
        if x > max_logit {
            max_logit = x;
        }
    }
    if !max_logit.is_finite() {
        return 0.0;
    }
    let mut sum_exp = 0.0f32;
    for &x in logits {
        let diff = x - max_logit;
        if diff > -20.0 {
            sum_exp += diff.exp();
        }
    }
    (chosen_logit - max_logit) - sum_exp.max(1e-12).ln()
}

fn is_sane_retry_candidate(source_text: &str, candidate: &str, norm_target: &str) -> bool {
    let c_trimmed = candidate.trim();
    if c_trimmed.is_empty() || looks_like_prompt_echo(source_text, c_trimmed) {
        return false;
    }
    let src_chars = source_text.trim().chars().count();
    let cand_chars = c_trimmed.chars().count();
    if src_chars >= 30 && (cand_chars < 4 || cand_chars > src_chars * 4) {
        return false;
    }
    if norm_target != "English"
        && src_chars >= 20
        && source_text.trim().eq_ignore_ascii_case(c_trimmed)
    {
        return false;
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn prepare_prompt_tokens(
    model: &LlamaModel,
    family: ModelFamily,
    _uses_hy_template: bool,
    _chat_template: Option<&LlamaChatTemplate>,
    normalized_source: &str,
    target_language: &str,
    style: &str,
    page_title: Option<&str>,
    glossary: &[crate::ai::GlossaryRule],
    history: &[ContextPair],
    omit_marker_clause: bool,
) -> (Vec<llama_cpp_2::token::LlamaToken>, u32) {
    let vocab = model.vocab();
    let src_toks = vocab
        .tokenize(normalized_source.as_bytes(), false, false)
        .len() as u32;
    let (formatted_prompt, add_bos) = format_family_prompt(
        family,
        normalized_source,
        target_language,
        style,
        page_title,
        glossary,
        history,
        omit_marker_clause,
    );
    let parse_special = formatted_prompt.contains("<｜hy_")
        || formatted_prompt.contains("<|")
        || formatted_prompt.contains("[|")
        || formatted_prompt.contains("<turn|>");
    let tokens = vocab.tokenize(formatted_prompt.as_bytes(), add_bos, parse_special);
    (tokens, src_toks)
}

fn finalize_translated_unit(
    family: ModelFamily,
    source_text: &str,
    target_language: &str,
    style: &str,
    raw: &str,
    history: &[ContextPair],
) -> String {
    let cleaned = clean_output_for_family(family, source_text, raw);
    let cleaned = if select_background_pairs(source_text, history).is_empty() {
        cleaned
    } else {
        let src_t = source_text.trim();
        let src_prefix: String = src_t.chars().take(16).collect();
        let non_overlapping_history: Vec<ContextPair> = history
            .iter()
            .filter(|pair| {
                let prev_t = pair.source.trim();
                if prev_t.is_empty() || prev_t == src_t {
                    return false;
                }
                if src_prefix.chars().count() >= 16 && prev_t.starts_with(&src_prefix) {
                    return false;
                }
                true
            })
            .cloned()
            .collect();
        strip_echoed_history_translations(&cleaned, &non_overlapping_history)
    };
    if cleaned.is_empty() {
        source_text.to_string()
    } else {
        let norm_target = normalize_target_language_for_hy_mt2(target_language);
        let quoted = preserve_outer_dialogue_quotes_for_target(source_text, &norm_target, cleaned);
        postprocess_translation_output(source_text, target_language, style, quoted)
    }
}

struct PreparedParallelJob {
    parent_idx: usize,
    part_idx: usize,
    source_text: String,
    seg_glossary: Vec<crate::ai::GlossaryRule>,
    tokens: Vec<llama_cpp_2::token::LlamaToken>,
    max_new: u32,
    reserved_kv: usize,
}

struct ActiveBatchSlot {
    slot_id: i32,
    parent_idx: usize,
    part_idx: usize,
    source_text: String,
    seg_glossary: Vec<crate::ai::GlossaryRule>,
    tokens: Vec<llama_cpp_2::token::LlamaToken>,
    prefill_sent: usize,
    cur_pos: i32,
    max_pos: i32,
    reserved_kv: usize,
    pending_token: Option<llama_cpp_2::token::LlamaToken>,
    pending_utf8: Vec<u8>,
    needs_sample_at_batch_idx: Option<i32>,
    output: String,
    decoder: encoding_rs::Decoder,
    rep_guard: RepetitionGuard,
    conf: ConfidenceTracker,
    sampler: LlamaSampler,
}

fn compute_shared_prefix(
    jobs: &std::collections::VecDeque<PreparedParallelJob>,
) -> Vec<llama_cpp_2::token::LlamaToken> {
    if jobs.len() < 2 {
        return Vec::new();
    }
    let mut counts: HashMap<&[llama_cpp_2::token::LlamaToken], usize> = HashMap::new();
    for job in jobs {
        if job.tokens.len() >= 10 {
            *counts.entry(&job.tokens[..8]).or_insert(0) += 1;
        }
    }
    let Some((&best_key, &cnt)) = counts.iter().max_by_key(|(_, c)| *c) else {
        return Vec::new();
    };
    if cnt < 2 {
        return Vec::new();
    }
    let matching: Vec<&[llama_cpp_2::token::LlamaToken]> = jobs
        .iter()
        .filter(|j| j.tokens.len() >= 10 && &j.tokens[..8] == best_key)
        .map(|j| j.tokens.as_slice())
        .collect();
    if matching.len() < 2 {
        return Vec::new();
    }
    let mut common = matching
        .iter()
        .map(|t| t.len().saturating_sub(1))
        .min()
        .unwrap_or(0);
    for toks in &matching[1..] {
        let lcp = matching[0]
            .iter()
            .zip(toks.iter())
            .take(common)
            .take_while(|(a, b)| a == b)
            .count();
        common = lcp;
    }
    if common >= 8 {
        matching[0][..common].to_vec()
    } else {
        Vec::new()
    }
}

#[allow(clippy::too_many_arguments)]
fn translate_parallel_batch(
    session: &mut HyMt2Session<'_>,
    model: &LlamaModel,
    uses_hy_template: bool,
    chat_template: Option<&LlamaChatTemplate>,
    segments: &[&SegmentInput],
    duplicates_for_slot: &[Vec<&SegmentInput>],
    target_language: &str,
    style: &str,
    page_title: Option<&str>,
    glossary: &[crate::ai::GlossaryRule],
    max_ctx_size: u32,
    cancel: &CancellationToken,
    progress_tx: &tokio::sync::mpsc::UnboundedSender<SegmentResult>,
) -> Result<Vec<String>, String> {
    let vocab = model.vocab();
    let norm_target = normalize_target_language_for_hy_mt2(target_language);
    let mut results: Vec<Option<String>> = vec![None; segments.len()];
    let mut queue =
        std::collections::VecDeque::<PreparedParallelJob>::with_capacity(segments.len());

    let emit_result =
        |job_idx: usize, final_text: String, cached: bool, results: &mut [Option<String>]| {
            let seg = segments[job_idx];
            results[job_idx] = Some(final_text.clone());
            let _ = progress_tx.send(SegmentResult {
                id: seg.id.clone(),
                translation: final_text.clone(),
                uncertain: false,
                notes: Vec::new(),
                cached,
            });
            if let Some(dups) = duplicates_for_slot.get(job_idx) {
                for dup_seg in dups {
                    let _ = progress_tx.send(SegmentResult {
                        id: dup_seg.id.clone(),
                        translation: final_text.clone(),
                        uncertain: false,
                        notes: Vec::new(),
                        cached: true,
                    });
                }
            }
        };

    let mut part_outputs: Vec<Vec<Option<String>>> = Vec::with_capacity(segments.len());
    let mut part_remaining: Vec<usize> = vec![0; segments.len()];

    for (parent_idx, seg) in segments.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err("번역을 취소했습니다.".into());
        }
        let parts =
            split_long_paragraph_sentences(&seg.text).unwrap_or_else(|| vec![seg.text.clone()]);
        let num_parts = parts.len();
        part_outputs.push(vec![None; num_parts]);
        part_remaining[parent_idx] = num_parts;

        for (part_idx, part_src) in parts.into_iter().enumerate() {
            let seg_glossary = filter_segment_glossary(&part_src, glossary);
            if let Some(shortcut) = glossary_exact_segment_shortcut(&part_src, &seg_glossary)
                .or_else(|| shortcut_translation(&part_src, target_language))
            {
                part_outputs[parent_idx][part_idx] = Some(shortcut);
                part_remaining[parent_idx] -= 1;
                continue;
            }
            let preprocessed = preprocess_source_text(&part_src, &norm_target, style);
            let normalized = apply_glossary_pre_substitute(&preprocessed, &seg_glossary);
            let (tokens, src_toks) = prepare_prompt_tokens(
                model,
                session.family,
                uses_hy_template,
                chat_template,
                &normalized,
                target_language,
                style,
                page_title,
                &[],
                &[],
                false,
            );
            if tokens.is_empty() {
                part_outputs[parent_idx][part_idx] = Some(part_src);
                part_remaining[parent_idx] -= 1;
                continue;
            }
            let max_new = estimate_max_output_tokens_for_prompt(
                src_toks,
                &normalized,
                &norm_target,
                max_ctx_size,
            );
            let reserved_kv = tokens.len() + max_new as usize + 8;
            queue.push_back(PreparedParallelJob {
                parent_idx,
                part_idx,
                source_text: part_src,
                seg_glossary,
                tokens,
                max_new,
                reserved_kv,
            });
        }

        if part_remaining[parent_idx] == 0 {
            let parts_done: Vec<String> = part_outputs[parent_idx]
                .iter()
                .map(|p| p.clone().unwrap_or_default())
                .collect();
            let joined = join_translated_sentences(&parts_done, &norm_target);
            emit_result(parent_idx, joined, false, &mut results);
        }
    }

    if queue.is_empty() {
        return Ok(results
            .into_iter()
            .enumerate()
            .map(|(i, item)| item.unwrap_or_else(|| segments[i].text.clone()))
            .collect());
    }

    // Schedule longest jobs first (LPT) so multi-slot GPU batches share decode steps across
    // long paragraphs instead of leaving the longest paragraph running solo at batch=1.
    queue.make_contiguous().sort_by(|a, b| {
        b.reserved_kv
            .cmp(&a.reserved_kv)
            .then_with(|| a.parent_idx.cmp(&b.parent_idx))
            .then_with(|| a.part_idx.cmp(&b.part_idx))
    });

    let has_prefix_slot = session.n_seq_max > 2;
    let max_slots = if has_prefix_slot {
        (session.n_seq_max - 1).clamp(1, 8) as usize
    } else {
        session.n_seq_max.clamp(1, 8) as usize
    };
    let prefix_seq_id = (session.n_seq_max - 1) as i32;
    let shared_prefix = if has_prefix_slot {
        compute_shared_prefix(&queue)
    } else {
        Vec::new()
    };
    let shared_prefix_len = shared_prefix.len();

    let mut initial_exclusive_kv = 0usize;
    for job in queue.iter().take(max_slots) {
        let excl = if shared_prefix_len >= 8 && job.tokens.starts_with(&shared_prefix) {
            job.reserved_kv.saturating_sub(shared_prefix_len)
        } else {
            job.reserved_kv
        };
        initial_exclusive_kv += excl;
    }

    let max_slot_budget = (initial_exclusive_kv + shared_prefix_len + 32)
        .min(6144)
        .min(max_ctx_size as usize) as u32;
    session.ensure_capacity(max_slot_budget, max_ctx_size)?;
    session.clear_all_kv();

    let mut prefix_kv_ready = false;
    let mut batch = LlamaBatch::new(512, session.n_seq_max as i32);
    if shared_prefix_len >= 8 && (shared_prefix_len + 32) < session.current_n_ctx as usize {
        for (chunk_idx, chunk) in shared_prefix.chunks(512).enumerate() {
            batch.clear();
            let base_pos = chunk_idx * 512;
            for (offset, &tok) in chunk.iter().enumerate() {
                batch
                    .add(tok, (base_pos + offset) as i32, &[prefix_seq_id], false)
                    .map_err(|e| format!("공통 접두사 배치 추가 오류: {e}"))?;
            }
            session
                .ctx
                .decode(&mut batch)
                .map_err(|e| format!("공통 접두사 디코딩 오류: {e}"))?;
        }
        prefix_kv_ready = true;
    }

    let active_prefix_cells = if prefix_kv_ready {
        shared_prefix_len
    } else {
        0
    };
    let kv_limit = (session.current_n_ctx as usize).saturating_sub(16 + active_prefix_cells);
    let mut slots: Vec<Option<ActiveBatchSlot>> = (0..max_slots).map(|_| None).collect();
    let mut active_reserved_kv = 0usize;
    let mut piece_buf = Vec::<u8>::with_capacity(32);
    let mut retry_bare: Vec<(usize, usize, String)> = Vec::new();
    let mut retry_low_conf: Vec<(usize, usize, String, String, ConfidenceSummary)> = Vec::new();

    loop {
        if cancel.is_cancelled() {
            session.clear_all_kv();
            return Err("번역을 취소했습니다.".into());
        }

        // Admit waiting jobs into idle slots while staying within unified KV cell budget.
        for s_idx in 0..max_slots {
            if slots[s_idx].is_some() {
                continue;
            }
            let Some(next_job) = queue.front() else {
                break;
            };
            let any_active = slots.iter().any(Option::is_some);
            let uses_shared = prefix_kv_ready && next_job.tokens.starts_with(&shared_prefix);
            let mut needed = if uses_shared {
                next_job.reserved_kv.saturating_sub(shared_prefix_len)
            } else {
                next_job.reserved_kv
            };
            if needed > kv_limit && !any_active {
                let prompt_exclusive = if uses_shared {
                    next_job.tokens.len().saturating_sub(shared_prefix_len)
                } else {
                    next_job.tokens.len()
                };
                let capped_new = kv_limit.saturating_sub(prompt_exclusive + 8);
                if capped_new == 0 {
                    let dropped = queue.pop_front().unwrap();
                    part_outputs[dropped.parent_idx][dropped.part_idx] = Some(dropped.source_text);
                    part_remaining[dropped.parent_idx] =
                        part_remaining[dropped.parent_idx].saturating_sub(1);
                    if part_remaining[dropped.parent_idx] == 0 {
                        let parts_done: Vec<String> = part_outputs[dropped.parent_idx]
                            .iter()
                            .map(|p| p.clone().unwrap_or_default())
                            .collect();
                        let joined = join_translated_sentences(&parts_done, &norm_target);
                        emit_result(dropped.parent_idx, joined, false, &mut results);
                    }
                    continue;
                }
                needed = prompt_exclusive + capped_new + 8;
            }
            if active_reserved_kv + needed > kv_limit {
                break;
            }
            let job = queue.pop_front().unwrap();
            let prompt_exclusive = if uses_shared {
                job.tokens.len().saturating_sub(shared_prefix_len)
            } else {
                job.tokens.len()
            };
            let effective_max_new = needed
                .saturating_sub(prompt_exclusive + 8)
                .min(job.max_new as usize) as u32;
            let _ = session
                .ctx
                .clear_kv_cache_seq(Some(s_idx as u32), None, None);
            let prefill_start = if uses_shared
                && session
                    .ctx
                    .copy_kv_cache_seq(
                        prefix_seq_id,
                        s_idx as i32,
                        Some(0),
                        Some(shared_prefix_len as u32),
                    )
                    .is_ok()
            {
                shared_prefix_len
            } else {
                0
            };
            let actual_reserved = if prefill_start > 0 {
                needed
            } else {
                job.reserved_kv
            };
            let prompt_len = job.tokens.len() as i32;
            let init_cap = (job.source_text.len() * 2).min(4096);
            active_reserved_kv += actual_reserved;
            slots[s_idx] = Some(ActiveBatchSlot {
                slot_id: s_idx as i32,
                parent_idx: job.parent_idx,
                part_idx: job.part_idx,
                source_text: job.source_text,
                seg_glossary: job.seg_glossary,
                tokens: job.tokens,
                prefill_sent: prefill_start,
                cur_pos: prefill_start as i32,
                max_pos: prompt_len.saturating_add(effective_max_new as i32),
                reserved_kv: actual_reserved,
                pending_token: None,
                pending_utf8: Vec::new(),
                needs_sample_at_batch_idx: None,
                output: String::with_capacity(init_cap),
                decoder: encoding_rs::UTF_8.new_decoder(),
                rep_guard: RepetitionGuard::new(),
                conf: ConfidenceTracker::new(),
                sampler: build_sampler_for_mode_and_family(
                    model,
                    session.family,
                    style,
                    RetryMode::Primary,
                    &[],
                ),
            });
        }

        if slots.iter().all(Option::is_none) && queue.is_empty() {
            break;
        }

        batch.clear();
        let decode_needed: usize = slots
            .iter()
            .filter(|s| s.as_ref().is_some_and(|st| st.pending_token.is_some()))
            .count();
        let mut rem_prefill = 512usize.saturating_sub(decode_needed);

        for slot in slots.iter_mut().flatten() {
            if rem_prefill == 0 {
                break;
            }
            if slot.prefill_sent >= slot.tokens.len() {
                continue;
            }
            let remaining = slot.tokens.len() - slot.prefill_sent;
            let take = remaining.min(rem_prefill);
            let start = slot.prefill_sent;
            let end = start + take;
            for (offset, &tok) in slot.tokens[start..end].iter().enumerate() {
                let global_idx = start + offset;
                let is_last_prompt = global_idx + 1 == slot.tokens.len();
                let batch_idx = batch.n_tokens();
                batch
                    .add(tok, global_idx as i32, &[slot.slot_id], is_last_prompt)
                    .map_err(|e| format!("병렬 프롬프트 배치 추가 오류: {e}"))?;
                if is_last_prompt {
                    slot.needs_sample_at_batch_idx = Some(batch_idx);
                }
            }
            slot.prefill_sent = end;
            slot.cur_pos = end as i32;
            rem_prefill -= take;
        }

        for slot in slots.iter_mut().flatten() {
            if let Some(tok) = slot.pending_token.take() {
                let batch_idx = batch.n_tokens();
                batch
                    .add(tok, slot.cur_pos, &[slot.slot_id], true)
                    .map_err(|e| format!("병렬 토큰 배치 추가 오류: {e}"))?;
                slot.cur_pos += 1;
                slot.needs_sample_at_batch_idx = Some(batch_idx);
            }
        }

        if batch.n_tokens() == 0 {
            break;
        }

        session
            .ctx
            .decode(&mut batch)
            .map_err(|e| format!("병렬 추론 디코딩 오류: {e}"))?;

        for s_idx in 0..max_slots {
            let mut finished = false;
            if let Some(slot) = slots[s_idx].as_mut()
                && let Some(batch_idx) = slot.needs_sample_at_batch_idx.take()
            {
                let (token, _) = sample_valid_utf8_token(
                    &session.ctx,
                    model,
                    &mut slot.sampler,
                    batch_idx,
                    &slot.pending_utf8,
                    &mut piece_buf,
                    &slot.output,
                    false,
                    &norm_target,
                    false,
                    false,
                    false,
                );
                if vocab.is_eog(token) {
                    finished = true;
                } else {
                    let lp = token_log_prob(session.ctx.get_logits_ith(batch_idx), token);
                    slot.conf.push(lp);
                    let pre_len = slot.output.len();
                    if !piece_buf.is_empty() {
                        update_pending_utf8(&mut slot.pending_utf8, &piece_buf);
                        if let Some(cap) = slot.decoder.max_utf8_buffer_length(piece_buf.len()) {
                            slot.output.reserve(cap);
                        }
                        let _ = slot
                            .decoder
                            .decode_to_string(&piece_buf, &mut slot.output, false);
                    }

                    if piece_might_complete_stop_marker(&piece_buf)
                        && has_stop_marker_for_family(session.family, &slot.output)
                    {
                        finished = true;
                    } else if let Some(trim_len) = slot.rep_guard.push_and_check(token, pre_len) {
                        slot.output.truncate(trim_len);
                        finished = true;
                    } else if slot.cur_pos >= slot.max_pos {
                        finished = true;
                    } else {
                        slot.pending_token = Some(token);
                    }
                }
            }

            if finished {
                let mut done = slots[s_idx].take().unwrap();
                let _ = done.decoder.decode_to_string(&[], &mut done.output, true);
                let _ = session
                    .ctx
                    .clear_kv_cache_seq(Some(done.slot_id as u32), None, None);
                active_reserved_kv = active_reserved_kv.saturating_sub(done.reserved_kv);
                let mut final_text = finalize_translated_unit(
                    session.family,
                    &done.source_text,
                    target_language,
                    style,
                    &done.output,
                    &[],
                );
                apply_glossary_post_enforce(&done.source_text, &mut final_text, &done.seg_glossary);
                let conf_summary = done.conf.summary();
                let quality_report =
                    evaluate_translation_quality(&done.source_text, &final_text, &norm_target, style);
                let dnt_miss = has_missing_dnt_glossary_term(&final_text, &done.seg_glossary);
                if looks_like_prompt_echo(&done.source_text, &final_text) {
                    retry_bare.push((done.parent_idx, done.part_idx, done.source_text));
                } else if conf_summary.is_low_confidence(done.source_text.chars().count())
                    || quality_report.has_any_defect()
                    || dnt_miss
                {
                    retry_low_conf.push((
                        done.parent_idx,
                        done.part_idx,
                        done.source_text,
                        final_text,
                        conf_summary,
                    ));
                } else {
                    part_outputs[done.parent_idx][done.part_idx] = Some(final_text);
                    part_remaining[done.parent_idx] =
                        part_remaining[done.parent_idx].saturating_sub(1);
                    if part_remaining[done.parent_idx] == 0 {
                        let parts_done: Vec<String> = part_outputs[done.parent_idx]
                            .iter()
                            .map(|p| p.clone().unwrap_or_default())
                            .collect();
                        let joined = join_translated_sentences(&parts_done, &norm_target);
                        emit_result(done.parent_idx, joined, false, &mut results);
                    }
                }
            }
        }
    }

    session.clear_all_kv();

    for (parent_idx, part_idx, part_src) in retry_bare {
        if cancel.is_cancelled() {
            return Err("번역을 취소했습니다.".into());
        }
        let (retried, _, _) = translate_single_unit_ext_with_metrics(
            session,
            model,
            uses_hy_template,
            chat_template,
            &part_src,
            target_language,
            style,
            None,
            glossary,
            &[],
            max_ctx_size,
            cancel,
            true,
            RetryMode::Primary,
            &[],
            None,
        )?;
        part_outputs[parent_idx][part_idx] = Some(retried);
        part_remaining[parent_idx] = part_remaining[parent_idx].saturating_sub(1);
        if part_remaining[parent_idx] == 0 {
            let parts_done: Vec<String> = part_outputs[parent_idx]
                .iter()
                .map(|p| p.clone().unwrap_or_default())
                .collect();
            let joined = join_translated_sentences(&parts_done, &norm_target);
            emit_result(parent_idx, joined, false, &mut results);
        }
    }

    for (parent_idx, part_idx, part_src, first_text, first_conf) in retry_low_conf {
        if cancel.is_cancelled() {
            return Err("번역을 취소했습니다.".into());
        }
        let mut best_text = first_text;
        let mut best_conf = first_conf;
        let mut best_report =
            evaluate_translation_quality(&part_src, &best_text, &norm_target, style);
        let mut utf8_suspects: Vec<LlamaToken> = Vec::new();
        if let Ok((cand2, cand2_conf, _)) = translate_single_unit_ext_with_metrics(
            session,
            model,
            uses_hy_template,
            chat_template,
            &part_src,
            target_language,
            style,
            page_title,
            glossary,
            &[],
            max_ctx_size,
            cancel,
            false,
            RetryMode::Stage1Retry,
            &[],
            Some(&mut utf8_suspects),
        ) && should_prefer_retry_candidate_with_report(
            &part_src,
            &norm_target,
            style,
            &best_text,
            best_conf,
            best_report,
            &cand2,
            cand2_conf,
            true,
        ) {
            best_report = evaluate_translation_quality(&part_src, &cand2, &norm_target, style);
            best_text = cand2;
            best_conf = cand2_conf;
        }
        let src_chars = part_src.chars().count();
        let part_seg_glossary = filter_segment_glossary(&part_src, glossary);
        let dnt_miss_part = has_missing_dnt_glossary_term(&best_text, &part_seg_glossary);
        if best_report.has_any_defect()
            || dnt_miss_part
            || (src_chars >= 28
                && best_conf.token_count >= 14
                && (best_conf.min_win4_logprob < -1.08 || best_conf.avg_logprob < -0.205))
        {
            let mut ban_tokens = std::mem::take(&mut utf8_suspects);
            if best_report.script_glitch {
                let extra =
                    collect_script_glitch_ban_tokens(model, &part_src, &best_text, &norm_target);
                for t in extra {
                    if !ban_tokens.contains(&t) {
                        ban_tokens.push(t);
                    }
                }
            }
            if best_report.untranslated_prose_residue {
                let extra = collect_untranslated_residue_ban_tokens(
                    model,
                    &part_src,
                    &best_text,
                    &norm_target,
                );
                for t in extra {
                    if !ban_tokens.contains(&t) {
                        ban_tokens.push(t);
                    }
                }
            }
            if best_report.repetition_or_truncation {
                let extra = collect_repeated_line_ban_tokens(
                    model,
                    &part_src,
                    &best_text,
                    &norm_target,
                );
                for t in extra {
                    if !ban_tokens.contains(&t) {
                        ban_tokens.push(t);
                    }
                }
            }
            if let Ok((cand3, cand3_conf, _)) = translate_single_unit_ext_with_metrics(
                session,
                model,
                uses_hy_template,
                chat_template,
                &part_src,
                target_language,
                style,
                page_title,
                glossary,
                &[],
                max_ctx_size,
                cancel,
                false,
                RetryMode::Stage2Clean,
                &ban_tokens,
                Some(&mut utf8_suspects),
            ) && should_prefer_retry_candidate_with_report(
                &part_src,
                &norm_target,
                style,
                &best_text,
                best_conf,
                best_report,
                &cand3,
                cand3_conf,
                true,
            ) {
                best_report = evaluate_translation_quality(&part_src, &cand3, &norm_target, style);
                best_text = cand3;
                best_conf = cand3_conf;
            }
        }
        if best_report.has_any_defect()
            || best_conf.min_win4_logprob < -1.15
            || best_conf.avg_logprob < -0.22
        {
            if let Some(sentences) = split_paragraph_sentences_for_refinement(&part_src) {
                if let Ok((sdr_text, sdr_conf)) = translate_paragraph_sentence_by_sentence_with_metrics(
                    session,
                    model,
                    uses_hy_template,
                    chat_template,
                    &sentences,
                    target_language,
                    style,
                    page_title,
                    glossary,
                    &[],
                    max_ctx_size,
                    cancel,
                ) && should_prefer_retry_candidate_with_report(
                    &part_src,
                    &norm_target,
                    style,
                    &best_text,
                    best_conf,
                    best_report,
                    &sdr_text,
                    sdr_conf,
                    false,
                ) {
                    best_text = sdr_text;
                }
            }
        }
        part_outputs[parent_idx][part_idx] = Some(best_text);
        part_remaining[parent_idx] = part_remaining[parent_idx].saturating_sub(1);
        if part_remaining[parent_idx] == 0 {
            let parts_done: Vec<String> = part_outputs[parent_idx]
                .iter()
                .map(|p| p.clone().unwrap_or_default())
                .collect();
            let joined = join_translated_sentences(&parts_done, &norm_target);
            emit_result(parent_idx, joined, false, &mut results);
        }
    }

    Ok(results
        .into_iter()
        .enumerate()
        .map(|(i, item)| item.unwrap_or_else(|| segments[i].text.clone()))
        .collect())
}

fn translate_segment_sequential(
    session: &mut HyMt2Session<'_>,
    model: &LlamaModel,
    uses_hy_template: bool,
    chat_template: Option<&LlamaChatTemplate>,
    source_text: &str,
    target_language: &str,
    style: &str,
    page_title: Option<&str>,
    glossary: &[crate::ai::GlossaryRule],
    history: &mut Vec<ContextPair>,
    max_ctx_size: u32,
    cancel: &CancellationToken,
) -> Result<String, String> {
    let (out, _, _) = translate_segment_sequential_with_metrics(
        session,
        model,
        uses_hy_template,
        chat_template,
        source_text,
        target_language,
        style,
        page_title,
        glossary,
        history,
        max_ctx_size,
        cancel,
    )?;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn translate_segment_sequential_with_metrics(
    session: &mut HyMt2Session<'_>,
    model: &LlamaModel,
    uses_hy_template: bool,
    chat_template: Option<&LlamaChatTemplate>,
    source_text: &str,
    target_language: &str,
    style: &str,
    page_title: Option<&str>,
    glossary: &[crate::ai::GlossaryRule],
    history: &mut Vec<ContextPair>,
    max_ctx_size: u32,
    cancel: &CancellationToken,
) -> Result<(String, ConfidenceSummary, bool), String> {
    if cancel.is_cancelled() {
        return Err("번역을 취소했습니다.".into());
    }
    if let Some(shortcut) = shortcut_translation(source_text, target_language) {
        return Ok((shortcut, ConfidenceSummary::default(), false));
    }

    // Large multi-line blocks (e.g. a whole light-novel <div> joined with <br>) lose coherence
    // and exceed optimal 1.8B attention span; translate line-by-line with running history instead.
    if segment_needs_line_split(source_text) {
        let lines: Vec<&str> = source_text.lines().collect();
        let norm_tgt = normalize_target_language_for_hy_mt2(target_language);
        let list_has_scope = lines.iter().any(|l| {
            split_list_bullet_prefix(l)
                .and_then(|(_, b)| split_changelog_scope_prefix(b))
                .is_some()
        });
        let bullet_total = lines
            .iter()
            .filter(|l| split_list_bullet_prefix(l).is_some())
            .count();
        let list_polite_help = norm_tgt == "Korean"
            && !is_dialogue_segment(source_text)
            && !list_has_scope
            && (bullet_total >= 2 || (lines.len() >= 2 && source_text.chars().count() <= 480))
            && lines.iter().any(|l| source_has_prohibition_or_request(l))
            && !matches!(
                style.trim(),
                "literal" | "novel" | "auto:novel" | "auto:casual"
            );
        let unit_style = if list_polite_help { "ui_polite" } else { style };
        let mut translated_lines = Vec::with_capacity(lines.len());
        let mut sum_lp = 0.0f32;
        let mut sum_min4 = 0.0f32;
        let mut total_toks = 0u32;
        let mut any_retried = false;
        for line in lines {
            if cancel.is_cancelled() {
                return Err("번역을 취소했습니다.".into());
            }
            if let Some(shortcut) = shortcut_translation(line, target_language) {
                translated_lines.push(shortcut);
                continue;
            }
            let is_bullet_line = split_list_bullet_prefix(line).is_some();
            let line_history: &[ContextPair] = if is_bullet_line { &[] } else { history };
            let (out_line, line_conf, line_retried) = translate_single_unit_with_metrics(
                session,
                model,
                uses_hy_template,
                chat_template,
                line,
                target_language,
                unit_style,
                page_title,
                glossary,
                line_history,
                max_ctx_size,
                cancel,
            )?;
            if line_conf.token_count > 0 {
                sum_lp += line_conf.avg_logprob * (line_conf.token_count as f32);
                if total_toks == 0 || line_conf.min_win4_logprob < sum_min4 {
                    sum_min4 = line_conf.min_win4_logprob;
                }
                total_toks += line_conf.token_count;
            }
            any_retried |= line_retried;
            if !is_bullet_line {
                push_history_pair(history, line, &out_line);
            }
            translated_lines.push(out_line);
        }
        let agg = ConfidenceSummary {
            avg_logprob: if total_toks > 0 {
                sum_lp / (total_toks as f32)
            } else {
                0.0
            },
            min_win4_logprob: sum_min4,
            token_count: total_toks,
        };
        return Ok((translated_lines.join("\n"), agg, any_retried));
    }

    let (translated, conf, mut retried) = translate_single_unit_with_metrics(
        session,
        model,
        uses_hy_template,
        chat_template,
        source_text,
        target_language,
        style,
        page_title,
        glossary,
        history,
        max_ctx_size,
        cancel,
    )?;
    let norm_tgt = normalize_target_language_for_hy_mt2(target_language);
    let dnt_terms: Vec<&str> = glossary
        .iter()
        .filter(|r| r.do_not_translate)
        .map(|r| r.source.as_str())
        .collect();
    let pollution = inspect_translation_pollution(
        session.family,
        source_text,
        &translated,
        &translated,
        &norm_tgt,
        &dnt_terms,
    );
    let mut final_text = translated;
    let mut final_conf = conf;
    if pollution.needs_retry() {
        retried = true;
        if pollution.line_count_mismatch && source_text.lines().filter(|l| !l.trim().is_empty()).count() >= 2 {
            let mut out_lines = Vec::new();
            for line in source_text.lines() {
                if cancel.is_cancelled() {
                    return Err("번역을 취소했습니다.".into());
                }
                if line.trim().is_empty() {
                    out_lines.push(String::new());
                    continue;
                }
                let (line_tr, _, _) = translate_single_unit_ext_with_metrics(
                    session,
                    model,
                    uses_hy_template,
                    chat_template,
                    line,
                    target_language,
                    style,
                    page_title,
                    glossary,
                    &[],
                    max_ctx_size,
                    cancel,
                    false,
                    RetryMode::Stage1Retry,
                    &[],
                    None,
                )?;
                out_lines.push(line_tr);
            }
            final_text = out_lines.join("\n");
        } else if let Some(sentences) = split_paragraph_sentences_for_refinement(source_text) {
            if let Ok((sdr_text, sdr_conf)) = translate_paragraph_sentence_by_sentence_with_metrics(
                session,
                model,
                uses_hy_template,
                chat_template,
                &sentences,
                target_language,
                style,
                page_title,
                glossary,
                &[],
                max_ctx_size,
                cancel,
            ) {
                final_text = sdr_text;
                final_conf = sdr_conf;
            }
        } else if let Ok((clean_tr, clean_conf, _)) = translate_single_unit_ext_with_metrics(
            session,
            model,
            uses_hy_template,
            chat_template,
            source_text,
            target_language,
            style,
            page_title,
            glossary,
            &[],
            max_ctx_size,
            cancel,
            false,
            RetryMode::Stage1Retry,
            &[],
            None,
        ) {
            final_text = clean_tr;
            final_conf = clean_conf;
        }
    }
    let post_pollution = inspect_translation_pollution(
        session.family,
        source_text,
        &final_text,
        &final_text,
        &norm_tgt,
        &dnt_terms,
    );
    let final_quality = evaluate_translation_quality(source_text, &final_text, &norm_tgt, style);
    if !retried && !post_pollution.needs_retry() && !final_quality.has_any_defect() {
        push_history_pair(history, source_text, &final_text);
    }
    Ok((final_text, final_conf, retried))
}

#[allow(clippy::too_many_arguments)]
fn translate_paragraph_sentence_by_sentence_with_metrics(
    session: &mut HyMt2Session<'_>,
    model: &LlamaModel,
    uses_hy_template: bool,
    chat_template: Option<&LlamaChatTemplate>,
    sentences: &[String],
    target_language: &str,
    style: &str,
    page_title: Option<&str>,
    glossary: &[crate::ai::GlossaryRule],
    base_history: &[ContextPair],
    max_ctx_size: u32,
    cancel: &CancellationToken,
) -> Result<(String, ConfidenceSummary), String> {
    let norm_target = normalize_target_language_for_hy_mt2(target_language);
    let mut sent_history = base_history.to_vec();
    let mut out_parts = Vec::with_capacity(sentences.len());
    let mut sum_lp = 0.0f32;
    let mut min_w4 = 0.0f32;
    let mut total_toks = 0u32;

    for sent in sentences {
        let (out_sent, sent_conf, _) = translate_single_unit_core_with_metrics(
            session,
            model,
            uses_hy_template,
            chat_template,
            sent,
            target_language,
            style,
            page_title,
            glossary,
            &sent_history,
            max_ctx_size,
            cancel,
            false,
        )?;
        if sent_conf.token_count > 0 {
            sum_lp += sent_conf.avg_logprob * (sent_conf.token_count as f32);
            if total_toks == 0 || sent_conf.min_win4_logprob < min_w4 {
                min_w4 = sent_conf.min_win4_logprob;
            }
            total_toks += sent_conf.token_count;
        }
        push_history_pair(&mut sent_history, sent, &out_sent);
        out_parts.push(out_sent);
    }

    let joined = join_translated_sentences(&out_parts, &norm_target);
    let agg = ConfidenceSummary {
        avg_logprob: if total_toks > 0 {
            sum_lp / (total_toks as f32)
        } else {
            0.0
        },
        min_win4_logprob: min_w4,
        token_count: total_toks,
    };
    Ok((joined, agg))
}

#[allow(clippy::too_many_arguments)]
fn translate_single_unit_with_metrics(
    session: &mut HyMt2Session<'_>,
    model: &LlamaModel,
    uses_hy_template: bool,
    chat_template: Option<&LlamaChatTemplate>,
    source_text: &str,
    target_language: &str,
    style: &str,
    page_title: Option<&str>,
    glossary: &[crate::ai::GlossaryRule],
    history: &[ContextPair],
    max_ctx_size: u32,
    cancel: &CancellationToken,
) -> Result<(String, ConfidenceSummary, bool), String> {
    translate_single_unit_core_with_metrics(
        session,
        model,
        uses_hy_template,
        chat_template,
        source_text,
        target_language,
        style,
        page_title,
        glossary,
        history,
        max_ctx_size,
        cancel,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn translate_single_unit_core_with_metrics(
    session: &mut HyMt2Session<'_>,
    model: &LlamaModel,
    uses_hy_template: bool,
    chat_template: Option<&LlamaChatTemplate>,
    source_text: &str,
    target_language: &str,
    style: &str,
    page_title: Option<&str>,
    glossary: &[crate::ai::GlossaryRule],
    history: &[ContextPair],
    max_ctx_size: u32,
    cancel: &CancellationToken,
    allow_sentence_split: bool,
) -> Result<(String, ConfidenceSummary, bool), String> {
    let mut utf8_suspects: Vec<LlamaToken> = Vec::new();
    let (first, first_conf, _) = translate_single_unit_ext_with_metrics(
        session,
        model,
        uses_hy_template,
        chat_template,
        source_text,
        target_language,
        style,
        page_title,
        glossary,
        history,
        max_ctx_size,
        cancel,
        false,
        RetryMode::Primary,
        &[],
        Some(&mut utf8_suspects),
    )?;
    if looks_like_prompt_echo(source_text, &first) {
        let (retried, ret_conf, _) = translate_single_unit_ext_with_metrics(
            session,
            model,
            uses_hy_template,
            chat_template,
            source_text,
            target_language,
            style,
            None,
            glossary,
            history,
            max_ctx_size,
            cancel,
            true,
            RetryMode::Primary,
            &[],
            None,
        )?;
        return Ok((retried, ret_conf, true));
    }
    let norm_target = normalize_target_language_for_hy_mt2(target_language);
    let active_seg_glossary = filter_segment_glossary(source_text, glossary);
    let mut best_text = first;
    let mut best_conf = first_conf;
    let mut had_history_echo = false;
    if !history.is_empty() && has_history_echo_in_translation(source_text, &best_text, history) {
        if let Ok((retried, ret_conf, _)) = translate_single_unit_ext_with_metrics(
            session,
            model,
            uses_hy_template,
            chat_template,
            source_text,
            target_language,
            style,
            page_title,
            glossary,
            &[],
            max_ctx_size,
            cancel,
            false,
            RetryMode::Primary,
            &[],
            Some(&mut utf8_suspects),
        ) && is_sane_retry_candidate(source_text, &retried, &norm_target)
            && !has_history_echo_in_translation(source_text, &retried, history)
        {
            best_text = retried;
            best_conf = ret_conf;
            had_history_echo = true;
        }
    }
    let retry_history: &[ContextPair] = if had_history_echo { &[] } else { history };
    let mut best_report =
        evaluate_translation_quality(source_text, &best_text, &norm_target, style);
    let mut dnt_miss = has_missing_dnt_glossary_term(&best_text, &active_seg_glossary);
    let src_chars = source_text.chars().count();
    let needs_retry =
        best_conf.is_low_confidence(src_chars) || best_report.has_any_defect() || dnt_miss;
    if !needs_retry {
        return Ok((best_text, best_conf, had_history_echo));
    }

    if let Ok((cand2, cand2_conf, _)) = translate_single_unit_ext_with_metrics(
        session,
        model,
        uses_hy_template,
        chat_template,
        source_text,
        target_language,
        style,
        page_title,
        glossary,
        retry_history,
        max_ctx_size,
        cancel,
        false,
        RetryMode::Stage1Retry,
        &[],
        Some(&mut utf8_suspects),
    ) && should_prefer_retry_candidate_with_report(
        source_text,
        &norm_target,
        style,
        &best_text,
        best_conf,
        best_report,
        &cand2,
        cand2_conf,
        true,
    ) {
        best_report = evaluate_translation_quality(source_text, &cand2, &norm_target, style);
        best_text = cand2;
        best_conf = cand2_conf;
        dnt_miss = has_missing_dnt_glossary_term(&best_text, &active_seg_glossary);
    }

    if best_report.has_any_defect()
        || dnt_miss
        || (src_chars >= 28
            && best_conf.token_count >= 14
            && (best_conf.min_win4_logprob < -1.08 || best_conf.avg_logprob < -0.205))
    {
        let mut ban_tokens = std::mem::take(&mut utf8_suspects);
        if best_report.script_glitch {
            let extra =
                collect_script_glitch_ban_tokens(model, source_text, &best_text, &norm_target);
            for t in extra {
                if !ban_tokens.contains(&t) {
                    ban_tokens.push(t);
                }
            }
        }
        if best_report.untranslated_prose_residue {
            let extra = collect_untranslated_residue_ban_tokens(
                model,
                source_text,
                &best_text,
                &norm_target,
            );
            for t in extra {
                if !ban_tokens.contains(&t) {
                    ban_tokens.push(t);
                }
            }
        }
        if best_report.repetition_or_truncation {
            let extra =
                collect_repeated_line_ban_tokens(model, source_text, &best_text, &norm_target);
            for t in extra {
                if !ban_tokens.contains(&t) {
                    ban_tokens.push(t);
                }
            }
        }
        if let Ok((cand3, cand3_conf, _)) = translate_single_unit_ext_with_metrics(
            session,
            model,
            uses_hy_template,
            chat_template,
            source_text,
            target_language,
            style,
            page_title,
            glossary,
            &[],
            max_ctx_size,
            cancel,
            false,
            RetryMode::Stage2Clean,
            &ban_tokens,
            Some(&mut utf8_suspects),
        ) && should_prefer_retry_candidate_with_report(
            source_text,
            &norm_target,
            style,
            &best_text,
            best_conf,
            best_report,
            &cand3,
            cand3_conf,
            true,
        ) {
            best_report = evaluate_translation_quality(source_text, &cand3, &norm_target, style);
            best_text = cand3;
            best_conf = cand3_conf;
        }
    }

    if allow_sentence_split
        && (best_report.has_any_defect()
            || best_conf.min_win4_logprob < -1.15
            || best_conf.avg_logprob < -0.22)
    {
        if let Some(sentences) = split_paragraph_sentences_for_refinement(source_text) {
            if let Ok((sdr_text, sdr_conf)) = translate_paragraph_sentence_by_sentence_with_metrics(
                session,
                model,
                uses_hy_template,
                chat_template,
                &sentences,
                target_language,
                style,
                page_title,
                glossary,
                retry_history,
                max_ctx_size,
                cancel,
            ) && should_prefer_retry_candidate_with_report(
                source_text,
                &norm_target,
                style,
                &best_text,
                best_conf,
                best_report,
                &sdr_text,
                sdr_conf,
                false,
            ) {
                best_text = sdr_text;
                best_conf = sdr_conf;
            }
        }
    }

    Ok((best_text, best_conf, true))
}

#[allow(clippy::too_many_arguments)]
fn translate_single_unit_ext_with_metrics(
    session: &mut HyMt2Session<'_>,
    model: &LlamaModel,
    uses_hy_template: bool,
    chat_template: Option<&LlamaChatTemplate>,
    source_text: &str,
    target_language: &str,
    style: &str,
    page_title: Option<&str>,
    glossary: &[crate::ai::GlossaryRule],
    history: &[ContextPair],
    max_ctx_size: u32,
    cancel: &CancellationToken,
    omit_marker_clause: bool,
    retry_mode: RetryMode,
    banned_tokens: &[LlamaToken],
    utf8_suspects_out: Option<&mut Vec<LlamaToken>>,
) -> Result<(String, ConfidenceSummary, bool), String> {
    let seg_glossary = filter_segment_glossary(source_text, glossary);
    if let Some(shortcut) = glossary_exact_segment_shortcut(source_text, &seg_glossary)
        .or_else(|| shortcut_translation(source_text, target_language))
    {
        return Ok((shortcut, ConfidenceSummary::default(), false));
    }
    let norm_target = normalize_target_language_for_hy_mt2(target_language);
    let preprocessed = preprocess_source_text(source_text, &norm_target, style);
    let normalized_source = apply_glossary_pre_substitute(&preprocessed, &seg_glossary);
    let (tokens, src_toks) = prepare_prompt_tokens(
        model,
        session.family,
        uses_hy_template,
        chat_template,
        &normalized_source,
        target_language,
        style,
        page_title,
        &[],
        history,
        omit_marker_clause,
    );
    if tokens.is_empty() {
        return Ok((String::new(), ConfidenceSummary::default(), false));
    }
    let max_gen = estimate_max_output_tokens_for_prompt(
        src_toks,
        &normalized_source,
        &norm_target,
        max_ctx_size,
    );
    let (raw, conf) = run_completion_with_metrics(
        session,
        model,
        tokens,
        style,
        max_ctx_size,
        max_gen,
        source_text.len(),
        cancel,
        retry_mode,
        banned_tokens,
        utf8_suspects_out,
        source_text,
        &norm_target,
    )?;
    let mut out = finalize_translated_unit(
        session.family,
        source_text,
        target_language,
        style,
        &raw,
        history,
    );
    apply_glossary_post_enforce(source_text, &mut out, &seg_glossary);
    Ok((out, conf, false))
}

#[allow(clippy::too_many_arguments)]
fn run_completion_with_metrics(
    session: &mut HyMt2Session<'_>,
    model: &LlamaModel,
    tokens: Vec<llama_cpp_2::token::LlamaToken>,
    style: &str,
    max_ctx_size: u32,
    max_new_tokens: u32,
    source_byte_len: usize,
    cancel: &CancellationToken,
    retry_mode: RetryMode,
    banned_tokens: &[LlamaToken],
    mut utf8_suspects_out: Option<&mut Vec<LlamaToken>>,
    source_text: &str,
    norm_target: &str,
) -> Result<(String, ConfidenceSummary), String> {
    if cancel.is_cancelled() {
        return Err("번역을 취소했습니다.".into());
    }
    if tokens.is_empty() {
        return Ok((String::new(), ConfidenceSummary::default()));
    }
    let vocab = model.vocab();

    let n_ctx_needed = (tokens.len() as u32 + max_new_tokens + 64)
        .min(max_ctx_size)
        .max(1536);
    session.ensure_capacity(n_ctx_needed, max_ctx_size)?;

    let mut prefix_len = 0usize;
    if session.family.capabilities().supports_kv_prefix_reuse
        && !session
            .family
            .capabilities()
            .prefer_clean_context_per_request
    {
        // Reuse the shared KV-cache prefix across consecutive sequential requests (`seq_id = 0`)
        // so shared prompt instructions / glossary / history prefixes are decoded only once.
        let common = session
            .cached_seq0_tokens
            .iter()
            .zip(tokens.iter())
            .take_while(|(a, b)| a == b)
            .count()
            .min(tokens.len().saturating_sub(1));
        if common >= 8
            && session
                .ctx
                .clear_kv_cache_seq(Some(0), Some(common as u32), None)
                .unwrap_or(false)
        {
            prefix_len = common;
        }
    }
    if prefix_len == 0 {
        session.ctx.clear_kv_cache();
    }
    session.cached_seq0_tokens.clear();

    let mut batch = LlamaBatch::new(512, 1);
    let total_prompt = tokens.len();
    for (chunk_idx, chunk) in tokens[prefix_len..].chunks(512).enumerate() {
        if cancel.is_cancelled() {
            return Err("번역을 취소했습니다.".into());
        }
        batch.clear();
        let base_pos = prefix_len + chunk_idx * 512;
        for (offset, &tok) in chunk.iter().enumerate() {
            let pos = (base_pos + offset) as i32;
            let is_last = base_pos + offset + 1 == total_prompt;
            batch
                .add(tok, pos, &[0], is_last)
                .map_err(|e| format!("프롬프트 배치 추가 오류: {e}"))?;
        }
        session
            .ctx
            .decode(&mut batch)
            .map_err(|e| format!("프롬프트 디코딩 오류: {e}"))?;
    }

    let mut sampler =
        build_sampler_for_mode_and_family(model, session.family, style, retry_mode, banned_tokens);
    let enforce_clean_script = matches!(retry_mode, RetryMode::Stage2Clean);
    let src_has_cyrillic = source_text
        .chars()
        .any(|c| ('\u{0400}'..='\u{04FF}').contains(&c));
    let src_has_arabic = source_text
        .chars()
        .any(|c| ('\u{0600}'..='\u{06FF}').contains(&c));
    let src_has_thai = source_text
        .chars()
        .any(|c| ('\u{0E00}'..='\u{0E7F}').contains(&c));
    let mut rep_guard = RepetitionGuard::new();
    let mut conf_tracker = ConfidenceTracker::new();
    let mut decoder = encoding_rs::UTF_8.new_decoder();
    let mut pending_utf8: Vec<u8> = Vec::new();
    let mut pending_utf8_tokens: Vec<LlamaToken> = Vec::new();
    let mut piece_buf = Vec::<u8>::with_capacity(32);
    let mut output = String::with_capacity((source_byte_len * 2).min(8192));
    let mut cur_pos = total_prompt as i32;
    let max_pos = (total_prompt as u32)
        .saturating_add(max_new_tokens)
        .min(session.ctx.n_ctx().saturating_sub(4));

    while (cur_pos as u32) < max_pos {
        if cancel.is_cancelled() {
            return Err("번역을 취소했습니다.".into());
        }
        let logit_idx = batch.n_tokens() - 1;
        let (token, bad_opt) = sample_valid_utf8_token(
            &session.ctx,
            model,
            &mut sampler,
            logit_idx,
            &pending_utf8,
            &mut piece_buf,
            &output,
            enforce_clean_script,
            norm_target,
            src_has_cyrillic,
            src_has_arabic,
            src_has_thai,
        );
        if let Some(bad_tok) = bad_opt
            && let Some(suspects) = utf8_suspects_out.as_deref_mut()
        {
            if !suspects.contains(&bad_tok) {
                suspects.push(bad_tok);
            }
            for &ptok in &pending_utf8_tokens {
                if !suspects.contains(&ptok) {
                    suspects.push(ptok);
                }
            }
        }
        if vocab.is_eog(token) {
            break;
        }
        let lp = token_log_prob(session.ctx.get_logits_ith(logit_idx), token);
        conf_tracker.push(lp);
        let pre_len = output.len();
        if !piece_buf.is_empty() {
            update_pending_utf8(&mut pending_utf8, &piece_buf);
            if pending_utf8.is_empty() {
                pending_utf8_tokens.clear();
            } else {
                pending_utf8_tokens.push(token);
            }
            if let Some(cap) = decoder.max_utf8_buffer_length(piece_buf.len()) {
                output.reserve(cap);
            }
            let _ = decoder.decode_to_string(&piece_buf, &mut output, false);
            if output[pre_len..].contains('\u{FFFD}')
                && let Some(suspects) = utf8_suspects_out.as_deref_mut()
                && !suspects.contains(&token)
            {
                suspects.push(token);
            }
        }

        if piece_might_complete_stop_marker(&piece_buf)
            && has_stop_marker_for_family(session.family, &output)
        {
            break;
        }
        if let Some(trim_len) = rep_guard.push_and_check(token, pre_len) {
            output.truncate(trim_len);
            break;
        }

        batch.clear();
        batch
            .add(token, cur_pos, &[0], true)
            .map_err(|e| format!("토큰 배치 추가 오류: {e}"))?;
        cur_pos += 1;
        session
            .ctx
            .decode(&mut batch)
            .map_err(|e| format!("토큰 생성 디코딩 오류: {e}"))?;
    }

    let _ = decoder.decode_to_string(&[], &mut output, true);
    if session.family.capabilities().supports_kv_prefix_reuse
        && !session
            .family
            .capabilities()
            .prefer_clean_context_per_request
    {
        session.cached_seq0_tokens = tokens;
    } else {
        session.cached_seq0_tokens.clear();
    }
    Ok((output, conf_tracker.summary()))
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutputPollutionReport {
    pub meta_leaked: bool,
    pub markers_corrupted: bool,
    pub excess_ja_cjk_residue: bool,
    pub ja_cjk_residue_ratio: f32,
    pub line_count_mismatch: bool,
}

impl OutputPollutionReport {
    pub fn needs_retry(&self) -> bool {
        self.meta_leaked
            || self.markers_corrupted
            || self.excess_ja_cjk_residue
            || self.line_count_mismatch
    }
}

pub fn estimate_approx_tokens(s: &str) -> usize {
    let mut cjk = 0usize;
    let mut ascii_bytes = 0usize;
    for ch in s.chars() {
        if ('\u{3040}'..='\u{30FF}').contains(&ch)
            || ('\u{4E00}'..='\u{9FFF}').contains(&ch)
            || ('\u{3400}'..='\u{4DBF}').contains(&ch)
            || ('\u{AC00}'..='\u{D7A3}').contains(&ch)
        {
            cjk += 1;
        } else if ch.is_ascii() && !ch.is_ascii_whitespace() {
            ascii_bytes += 1;
        }
    }
    let cjk_toks = ((cjk as f32) * 1.2).ceil() as usize;
    let ascii_toks = ((ascii_bytes as f32) / 3.5).ceil() as usize;
    cjk_toks + ascii_toks
}

pub fn count_non_empty_lines(s: &str) -> usize {
    s.lines().filter(|l| !l.trim().is_empty()).count()
}

pub fn extract_inline_marker_ids(s: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut rest = s;
    while let Some(open) = rest.find("[[") {
        let after = &rest[open + 2..];
        let Some(close) = after.find("]]") else {
            break;
        };
        let inner = &after[..close];
        if inner.starts_with("img")
            && inner.len() > 3
            && inner[3..].chars().all(|c| c.is_ascii_digit())
        {
            ids.push(inner.to_string());
        } else if let Some((id_part, _)) = inner.split_once('|') {
            let id_t = id_part.trim();
            if !id_t.is_empty() && id_t.chars().all(|c| c.is_ascii_digit()) {
                ids.push(id_t.to_string());
            }
        }
        rest = &after[close + 2..];
    }
    ids
}

pub fn inspect_translation_pollution(
    family: ModelFamily,
    source_text: &str,
    raw_output: &str,
    cleaned_output: &str,
    norm_target: &str,
    dnt_terms: &[&str],
) -> OutputPollutionReport {
    let lower_raw = raw_output.to_ascii_lowercase();
    let lower_src = source_text.to_ascii_lowercase();
    let meta_markers = [
        "[background information]",
        "[source text]",
        "[출처 텍스트]",
        "[원문 텍스트]",
        "[배경 정보]",
        "<context>",
        "</context>",
        "<recent_context>",
        "translates to \"",
    ];
    let mut meta_leaked = meta_markers
        .iter()
        .any(|m| lower_raw.contains(m) && !lower_src.contains(m));
    if !meta_leaked && !source_text.contains("->") && cleaned_output.contains("->") {
        meta_leaked = cleaned_output.lines().any(|l| l.contains(" -> "));
    }

    let src_markers = extract_inline_marker_ids(source_text);
    let out_markers = extract_inline_marker_ids(cleaned_output);
    let markers_corrupted = src_markers.iter().any(|id| !out_markers.contains(id));

    let src_has_kana = source_text
        .chars()
        .any(|c| ('\u{3040}'..='\u{30FF}').contains(&c));
    let src_has_hanzi = source_text
        .chars()
        .any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c));
    let mut excess_ja_cjk_residue = false;
    let mut ja_cjk_residue_ratio = 0.0f32;
    if norm_target == "Korean" && (src_has_kana || src_has_hanzi) {
        let mut scrubbed = unwrap_inline_markers_for_shortcut(cleaned_output);
        for term in dnt_terms {
            let t = term.trim();
            if !t.is_empty() {
                scrubbed = scrubbed.replace(t, "");
            }
        }
        let mut kana = 0usize;
        let mut hanzi = 0usize;
        let mut total_letters = 0usize;
        for ch in scrubbed.chars() {
            if ('\u{3040}'..='\u{30FF}').contains(&ch) {
                kana += 1;
                total_letters += 1;
            } else if ('\u{4E00}'..='\u{9FFF}').contains(&ch)
                || ('\u{3400}'..='\u{4DBF}').contains(&ch)
            {
                hanzi += 1;
                total_letters += 1;
            } else if ('\u{AC00}'..='\u{D7A3}').contains(&ch)
                || ('\u{3131}'..='\u{318E}').contains(&ch)
                || ch.is_ascii_alphabetic()
            {
                total_letters += 1;
            }
        }
        if total_letters > 0 {
            ja_cjk_residue_ratio = ((kana + hanzi) as f32) / (total_letters as f32);
            if total_letters >= 4
                && (ja_cjk_residue_ratio >= 0.15
                    || (src_has_kana && kana >= 2 && ja_cjk_residue_ratio >= 0.10))
            {
                excess_ja_cjk_residue = true;
            }
        }
    }

    let src_lines = count_non_empty_lines(source_text);
    let out_lines = count_non_empty_lines(cleaned_output);
    let line_count_mismatch = family == ModelFamily::HyMt3
        && ((src_lines >= 2 && out_lines != src_lines) || (src_lines == 1 && out_lines >= 2));

    OutputPollutionReport {
        meta_leaked,
        markers_corrupted,
        excess_ja_cjk_residue,
        ja_cjk_residue_ratio,
        line_count_mismatch,
    }
}

fn format_qwen35_xml_user_prompt(
    source_text: &str,
    norm_target: &str,
    style: &str,
    page_title: Option<&str>,
    glossary: &[crate::ai::GlossaryRule],
    history: &[ContextPair],
    omit_marker_clause: bool,
) -> String {
    let is_dialogue = is_dialogue_segment(source_text);
    let style_clause = hy_mt2_style_tag(style, source_text, is_dialogue)
        .map(|tag| format!(" Style: [{tag}]."))
        .unwrap_or_default();
    let mut ctx_parts: Vec<String> = Vec::new();
    let clean_topic = page_title.and_then(sanitize_page_title_context).filter(|t| {
        !is_dialogue
            && source_text.chars().count() >= 8
            && !source_text
                .to_ascii_lowercase()
                .contains(&t.to_ascii_lowercase())
    });
    if let Some(topic) = clean_topic {
        ctx_parts.push(format!(
            "<topic note=\"genre/background hint only; do NOT replace source words with title words\">{topic}</topic>"
        ));
    }
    if !glossary.is_empty() {
        let mut g_lines = Vec::new();
        for rule in glossary.iter().take(12) {
            let target = if rule.do_not_translate {
                rule.source.as_str()
            } else {
                rule.translation.as_str()
            };
            g_lines.push(format!("{} => {}", rule.source, target));
        }
        ctx_parts.push(format!("<glossary>\n{}\n</glossary>", g_lines.join("\n")));
    }
    let bg_lines = select_background_pairs(source_text, history);
    if !bg_lines.is_empty() {
        ctx_parts.push(format!(
            "<recent_context>\n{}\n</recent_context>",
            bg_lines.join("\n")
        ));
    }
    let has_markers =
        !omit_marker_clause && source_text.contains("[[") && source_text.contains("]]");
    let has_link_markers = has_markers && source_text.contains('|');
    let has_img_markers = !omit_marker_clause && source_text.contains("[[img");
    let marker_clause = if has_link_markers && has_img_markers {
        ", preserving [[0|...]] and [[img0]] markers verbatim"
    } else if has_link_markers {
        ", preserving [[0|...]] markers verbatim"
    } else if has_img_markers {
        ", preserving [[img0]] markers verbatim"
    } else if has_markers {
        ", preserving [[0|...]] markers verbatim"
    } else {
        ""
    };
    let ctx_block = if ctx_parts.is_empty() {
        String::new()
    } else {
        format!("<context>\n{}\n</context>\n\n", ctx_parts.join("\n"))
    };
    format!(
        "{ctx_block}<source>\n{source_text}\n</source>\n\nTranslate ONLY the text inside <source>...</source> into {norm_target}{marker_clause}.{style_clause} Never output <context>, <source>, XML tags, explanations, or thinking."
    )
}

#[allow(clippy::too_many_arguments)]
pub fn format_family_prompt(
    family: ModelFamily,
    source_text: &str,
    target_language: &str,
    style: &str,
    page_title: Option<&str>,
    glossary: &[crate::ai::GlossaryRule],
    history: &[ContextPair],
    omit_marker_clause: bool,
) -> (String, bool) {
    match family {
        ModelFamily::HyMt2 | ModelFamily::HyMt3 => {
            let user_prompt = format_single_prompt_ext_with_topic(
                source_text,
                target_language,
                style,
                page_title,
                glossary,
                history,
                omit_marker_clause,
            );
            (
                format!("<｜hy_begin▁of▁sentence｜><｜hy_User｜>{user_prompt}<｜hy_Assistant｜>"),
                false,
            )
        }
        ModelFamily::Qwen35 => {
            let norm_target = normalize_target_language_for_hy_mt2(target_language);
            let is_dialogue = is_dialogue_segment(source_text);
            let style_suffix = hy_mt2_style_tag(style, source_text, is_dialogue)
                .map(|tag| format!(" Style: [{tag}]."))
                .unwrap_or_default();
            let sys = format!(
                "You are a professional translator. Output ONLY the translated text into {norm_target} with no explanations, notes, XML tags, or thinking. Preserve every [[n|...]] and [[imgN]] marker verbatim. Follow all glossary rules and do NOT translate protected terms.{style_suffix}"
            );
            let user_prompt = format_qwen35_xml_user_prompt(
                source_text,
                &norm_target,
                style,
                page_title,
                glossary,
                history,
                omit_marker_clause,
            );
            (
                format!(
                    "<|im_start|>system\n{sys}<|im_end|>\n<|im_start|>user\n{user_prompt}<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n"
                ),
                false,
            )
        }
        ModelFamily::Gemma4 => {
            let norm_target = normalize_target_language_for_hy_mt2(target_language);
            let is_dialogue = is_dialogue_segment(source_text);
            let style_suffix = hy_mt2_style_tag(style, source_text, is_dialogue)
                .map(|tag| format!(" Style: [{tag}]."))
                .unwrap_or_default();
            let sys = format!(
                "You are a professional translator into {norm_target}. Rules: (1) Output ONLY the translated text—no thinking, notes, explanations, or wrapping quotes. (2) Keep dialogue speech register (polite vs. casual / 존댓말·반말) consistent for each speaker. (3) Keep character names and proper nouns consistent across the page, obey glossary/do-NOT-translate terms, and preserve every [[n|...]] and [[imgN]] marker verbatim.{style_suffix}"
            );
            let user_prompt = format_single_prompt_ext_with_topic(
                source_text,
                target_language,
                style,
                page_title,
                glossary,
                history,
                omit_marker_clause,
            );
            (
                format!(
                    "<|turn>system\n{sys}<turn|>\n<|turn>user\n{user_prompt}<turn|>\n<|turn>model\n"
                ),
                true,
            )
        }
    }
}

#[allow(dead_code)]
pub fn format_chat_prompt(
    model: &LlamaModel,
    uses_hy_template: bool,
    chat_template: Option<&LlamaChatTemplate>,
    user_prompt: &str,
) -> String {
    format_chat_prompt_ext(model, uses_hy_template, chat_template, None, user_prompt)
}

pub fn format_chat_prompt_ext(
    model: &LlamaModel,
    uses_hy_template: bool,
    chat_template: Option<&LlamaChatTemplate>,
    system_prompt: Option<&str>,
    user_prompt: &str,
) -> String {
    if uses_hy_template {
        // Tencent Hy-MT2 has no default system prompt.
        return format!("<｜hy_begin▁of▁sentence｜><｜hy_User｜>{user_prompt}<｜hy_Assistant｜>");
    }
    if let Some(tmpl) = chat_template {
        let mut msgs = Vec::with_capacity(2);
        if let Some(sys) = system_prompt.filter(|s| !s.trim().is_empty())
            && let Ok(m) = LlamaChatMessage::new("system".to_string(), sys.to_string())
        {
            msgs.push(m);
        }
        if let Ok(u) = LlamaChatMessage::new("user".to_string(), user_prompt.to_string()) {
            msgs.push(u);
        }
        if !msgs.is_empty()
            && let Ok(rendered) = model.apply_chat_template(tmpl, &msgs, true)
            && !rendered.trim().is_empty()
        {
            return rendered;
        }
    }
    format!("<｜hy_begin▁of▁sentence｜><｜hy_User｜>{user_prompt}<｜hy_Assistant｜>")
}

pub fn normalize_target_language_for_hy_mt2(lang: &str) -> String {
    let trimmed = lang.trim();
    match trimmed.to_lowercase().as_str() {
        "ko" | "kor" | "korean" | "한국어" => "Korean".into(),
        "en" | "eng" | "english" | "영어" => "English".into(),
        "ja" | "jpn" | "japanese" | "일본어" | "日本語" => "Japanese".into(),
        "zh" | "zh-cn" | "zh_cn" | "zh-hans" | "chinese" | "simplified chinese"
        | "chinese (simplified)" | "chinese(simplified)" | "중국어" | "중국어(간체)"
        | "간체중국어" | "中文" | "简体中文" | "中文(简体)" => "Chinese".into(),
        "zh-tw" | "zh_tw" | "zh-hant" | "zh-hk" | "traditional chinese"
        | "chinese (traditional)" | "chinese(traditional)" | "중국어(번체)" | "번체중국어"
        | "繁體中文" | "中文(繁體)" => "Traditional Chinese".into(),
        "yue" | "cantonese" | "광둥어" | "粵語" => "Cantonese".into(),
        "fr" | "fra" | "french" | "프랑스어" | "français" => "French".into(),
        "de" | "deu" | "german" | "독일어" | "deutsch" => "German".into(),
        "es" | "spa" | "spanish" | "스페인어" | "español" => "Spanish".into(),
        "pt" | "por" | "portuguese" | "포르투갈어" | "português" => "Portuguese".into(),
        "it" | "ita" | "italian" | "이탈리아어" | "italiano" => "Italian".into(),
        "ru" | "rus" | "russian" | "러시아어" | "русский" => "Russian".into(),
        "ar" | "ara" | "arabic" | "아랍어" | "العربية" => "Arabic".into(),
        "vi" | "vie" | "vietnamese" | "베트남어" | "tiếng việt" => "Vietnamese".into(),
        "th" | "tha" | "thai" | "태국어" | "ไทย" => "Thai".into(),
        "id" | "ind" | "indonesian" | "인도네시아어" | "bahasa indonesia" => {
            "Indonesian".into()
        }
        "hi" | "hin" | "hindi" | "힌디어" | "हिन्दी" => "Hindi".into(),
        "tr" | "tur" | "turkish" | "터키어" | "튀르키예어" | "türkçe" => "Turkish".into(),
        "pl" | "pol" | "polish" | "폴란드어" | "polski" => "Polish".into(),
        "nl" | "nld" | "dutch" | "네덜란드어" | "nederlands" => "Dutch".into(),
        "uk" | "ukr" | "ukrainian" | "우크라이나어" | "українська" => {
            "Ukrainian".into()
        }
        "cs" | "ces" | "czech" | "체코어" | "čeština" => "Czech".into(),
        "fa" | "fas" | "persian" | "페르시아어" | "فارسی" => "Persian".into(),
        "he" | "heb" | "hebrew" | "히브리어" | "עברית" => "Hebrew".into(),
        "ms" | "msa" | "malay" | "말레이어" | "bahasa melayu" => "Malay".into(),
        "tl" | "fil" | "filipino" | "tagalog" | "필리핀어" | "타갈로그어" => {
            "Filipino".into()
        }
        "bo" | "tibetan" | "티베트어" => "Tibetan".into(),
        "mn" | "mongolian" | "몽골어" => "Mongolian".into(),
        "ug" | "uyghur" | "위구르어" => "Uyghur".into(),
        "kk" | "kazakh" | "카자흐어" => "Kazakh".into(),
        "km" | "khmer" | "크메르어" => "Khmer".into(),
        "my" | "burmese" | "미얀마어" => "Burmese".into(),
        _ => trimmed.to_string(),
    }
}

fn hy_mt2_zh_language_name(norm_lang: &str) -> &str {
    match norm_lang {
        "Korean" => "韩语",
        "English" => "英语",
        "Japanese" => "日语",
        "Chinese" => "中文",
        "Traditional Chinese" => "繁体中文",
        "Cantonese" => "粤语",
        "French" => "法语",
        "German" => "德语",
        "Spanish" => "西班牙语",
        "Portuguese" => "葡萄牙语",
        "Italian" => "意大利语",
        "Russian" => "俄语",
        "Arabic" => "阿拉伯语",
        "Vietnamese" => "越南语",
        "Thai" => "泰语",
        "Indonesian" => "印度尼西亚语",
        "Hindi" => "印地语",
        "Turkish" => "土耳其语",
        "Polish" => "波兰语",
        "Dutch" => "荷兰语",
        "Ukrainian" => "乌克兰语",
        "Czech" => "捷克语",
        "Persian" => "波斯语",
        "Hebrew" => "希伯来语",
        "Malay" => "马来语",
        "Filipino" => "菲律宾语",
        "Tibetan" => "藏语",
        "Mongolian" => "蒙古语",
        "Uyghur" => "维吾尔语",
        "Kazakh" => "哈萨克语",
        "Khmer" => "高棉语",
        "Burmese" => "缅甸语",
        _ => norm_lang,
    }
}

fn source_is_chinese(source_text: &str) -> bool {
    let mut hanzi = 0usize;
    for ch in source_text.chars() {
        match ch {
            '\u{AC00}'..='\u{D7A3}' | '\u{3131}'..='\u{318E}' => return false,
            '\u{3040}'..='\u{30FF}' | '\u{FF65}'..='\u{FF9F}' => return false,
            '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' => hanzi += 1,
            _ => {}
        }
    }
    hanzi > 0
}

pub fn hy_mt2_sampling_params(style: &str) -> (f32, f32, f32) {
    match style.trim() {
        "literal" | "auto:technical" => (0.08, 1.00, 0.75),
        "auto:wiki" => (0.10, 1.00, 0.78),
        "novel" | "auto:novel" => (0.12, 1.00, 0.80),
        "auto:casual" => (0.16, 1.01, 0.80),
        "polished" => (0.22, 1.01, 0.80),
        _ => (0.15, 1.01, 0.80),
    }
}

pub fn is_dialogue_segment(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let is_cjk = has_cjk_or_kana(trimmed);
    const QUOTE_PAIRS: [(char, char); 6] = [
        ('「', '」'),
        ('『', '』'),
        ('“', '”'),
        ('"', '"'),
        ('〝', '〟'),
        ('（', '）'),
    ];
    if QUOTE_PAIRS
        .iter()
        .any(|&(open, close)| trimmed.starts_with(open) && trimmed.ends_with(close))
        || (is_cjk && trimmed.starts_with('(') && trimmed.ends_with(')'))
    {
        return true;
    }
    let lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() > 1 {
        let dialogue_lines = lines
            .iter()
            .filter(|l| is_dialogue_line(l, is_cjk))
            .count();
        if dialogue_lines * 2 > lines.len() {
            return true;
        }
    }
    false
}

fn is_polluted_history_translation(source: &str, translation: &str) -> bool {
    const ECHO_MARKERS: &[&str] = &[
        "[Background Information]",
        "[Source Text]",
        "[배경 정보]",
        "[출처 텍스트]",
        "[원문 텍스트]",
        "Reference the following translations",
        "Please translate the following text",
    ];
    if ECHO_MARKERS.iter().any(|m| translation.contains(m)) {
        return true;
    }
    if (translation.contains(" -> ") || translation.contains(" → "))
        && !source.contains("->")
        && !source.contains('→')
    {
        return true;
    }
    false
}

fn push_history_pair(history: &mut Vec<ContextPair>, source: &str, translation: &str) {
    let s = source.trim();
    let t = translation.trim();
    if s.is_empty() || t.is_empty() || is_polluted_history_translation(s, t) {
        return;
    }
    if let Some(existing) = history.iter_mut().find(|pair| pair.source.trim() == s) {
        existing.translation = Some(t.to_string());
    } else {
        history.push(ContextPair {
            source: s.to_string(),
            translation: Some(t.to_string()),
        });
    }
    if history.len() > 260 {
        history.drain(..history.len() - 260);
    }
}

fn merge_context_pairs(target: &mut Vec<ContextPair>, incoming: &[ContextPair]) {
    for item in incoming {
        let s = item.source.trim();
        if s.is_empty() {
            continue;
        }
        let tr = item
            .translation
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty() && !is_polluted_history_translation(s, t))
            .map(str::to_string);
        if let Some(existing) = target.iter_mut().find(|pair| pair.source.trim() == s) {
            if tr.is_some() && existing.translation.is_none() {
                existing.translation = tr;
            }
        } else {
            target.push(ContextPair {
                source: s.to_string(),
                translation: tr,
            });
        }
    }
}

fn is_kanji(c: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c)
}

fn is_katakana_word_char(c: char) -> bool {
    ('\u{30A1}'..='\u{30F6}').contains(&c) || c == 'ー' || c == 'ヴ'
}

fn extract_domain_terms(text: &str) -> HashSet<String> {
    let mut terms = HashSet::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if is_katakana_word_char(chars[i]) {
            let start = i;
            while i < chars.len() && is_katakana_word_char(chars[i]) {
                i += 1;
            }
            if i - start >= 2 {
                terms.insert(chars[start..i].iter().collect());
            }
            continue;
        }
        if is_kanji(chars[i]) {
            let start = i;
            while i < chars.len() && is_kanji(chars[i]) {
                i += 1;
            }
            if i - start >= 2 {
                terms.insert(chars[start..i].iter().collect());
            }
            continue;
        }
        if chars[i].is_ascii_uppercase() {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || chars[i] == '-' || chars[i] == '\'')
            {
                i += 1;
            }
            if i - start >= 3 {
                let word: String = chars[start..i].iter().collect();
                if !matches!(
                    word.as_str(),
                    "The"
                        | "This"
                        | "That"
                        | "These"
                        | "Those"
                        | "When"
                        | "Where"
                        | "What"
                        | "Why"
                        | "How"
                        | "And"
                        | "But"
                        | "For"
                        | "With"
                        | "From"
                        | "Then"
                        | "She"
                        | "Her"
                        | "His"
                        | "They"
                        | "You"
                        | "Wait"
                        | "Please"
                        | "Don't"
                        | "Doesn't"
                        | "Isn't"
                ) {
                    terms.insert(word);
                }
            }
            continue;
        }
        i += 1;
    }
    terms
}

fn has_cjk_or_kana(text: &str) -> bool {
    text.chars().any(|c| {
        ('\u{3040}'..='\u{30FF}').contains(&c)
            || ('\u{4E00}'..='\u{9FFF}').contains(&c)
            || ('\u{3400}'..='\u{4DBF}').contains(&c)
    })
}

pub fn select_background_pairs(source_text: &str, history: &[ContextPair]) -> Vec<String> {
    if history.is_empty() {
        return Vec::new();
    }
    // Very short interjections or monologues (e.g. 「ああ」, （そういう事か）, 「……ふむ」) do not need
    // multi-sentence background pairs; omitting them prevents context-bleed hallucinations and
    // cuts prompt prefill latency by ~3x.
    let current_terms = extract_domain_terms(source_text);
    if source_text.trim().chars().count() <= 14 && current_terms.is_empty() {
        return Vec::new();
    }

    let translated_indices: Vec<usize> = history
        .iter()
        .enumerate()
        .filter_map(|(idx, pair)| {
            pair.translation
                .as_deref()
                .filter(|t| {
                    !t.trim().is_empty() && !is_polluted_history_translation(&pair.source, t)
                })
                .map(|_| idx)
        })
        .collect();

    if translated_indices.is_empty() {
        return history
            .iter()
            .rev()
            .take(1)
            .filter_map(|p| {
                let s = p.source.trim();
                (!s.is_empty()).then(|| format!("(preceding scene, do not translate): {s}"))
            })
            .collect();
    }

    let recent_start = translated_indices.len().saturating_sub(1);
    let recent_slice = &translated_indices[recent_start..];
    let earlier_slice = &translated_indices[..recent_start];

    let mut chosen = Vec::new();
    if !current_terms.is_empty() && !earlier_slice.is_empty() {
        let mut anchor_count = 0usize;
        for &idx in earlier_slice {
            let candidate = &history[idx].source;
            if current_terms.iter().any(|term| candidate.contains(term)) {
                chosen.push(idx);
                anchor_count += 1;
                if anchor_count >= 1 {
                    break;
                }
            }
        }
    }

    // Prevent cross-speaker register bleed in 3-party scenes and prevent 1.8B Q6_K from echoing
    // long unrelated web-article paragraphs from [Background Information].
    let cur_is_dlg = is_dialogue_segment(source_text);
    let cur_chars = source_text.trim().chars().count();
    let cur_has_cjk = has_cjk_or_kana(source_text);
    let cur_upper = source_text.chars().filter(|c| c.is_ascii_uppercase()).count();
    let cur_lower = source_text.chars().filter(|c| c.is_ascii_lowercase()).count();
    if !cur_is_dlg && (source_text.contains(';') || (cur_upper > cur_lower && cur_chars > 20)) {
        return Vec::new();
    }
    let cur_reg = crate::ai::detect_dialogue_register(source_text);
    for &idx in recent_slice {
        if has_cjk_or_kana(&history[idx].source) != cur_has_cjk {
            continue;
        }
        let prev_trimmed = history[idx].source.trim();
        let src_trimmed_cur = source_text.trim();
        if !cur_is_dlg
            && (prev_trimmed.contains(';')
                || prev_trimmed == src_trimmed_cur
                || split_list_bullet_prefix(prev_trimmed).is_some())
        {
            continue;
        }
        if cur_is_dlg && is_dialogue_segment(&history[idx].source) {
            let prev_reg = crate::ai::detect_dialogue_register(&history[idx].source);
            if (cur_reg == crate::ai::DialogueRegister::Casual
                && prev_reg == crate::ai::DialogueRegister::Polite)
                || (cur_reg == crate::ai::DialogueRegister::Polite
                    && prev_reg == crate::ai::DialogueRegister::Casual)
            {
                continue;
            }
        }
        // For non-dialogue prose, only include the preceding line if it shares a domain term
        // or is short narrative context (< 90 chars) so 1.8B Q6_K never re-translates unrelated paragraphs.
        let prev_chars = prev_trimmed.chars().count();
        if !cur_is_dlg
            && (cur_chars > 90 || prev_chars > 120)
            && !current_terms
                .iter()
                .any(|term| history[idx].source.contains(term))
        {
            continue;
        }
        if !chosen.contains(&idx) {
            chosen.push(idx);
        }
    }

    let mut out = Vec::new();
    let mut total_tokens = 0usize;
    for idx in chosen.into_iter().take(3) {
        let Some(ref tgt) = history[idx].translation else {
            continue;
        };
        let src_trimmed = history[idx].source.trim().replace('\n', " ");
        let tgt_trimmed = tgt.trim().replace('\n', " ");
        if src_trimmed.chars().count() > 160 || tgt_trimmed.chars().count() > 200 {
            continue;
        }
        let line = format!("{src_trimmed} -> {tgt_trimmed}");
        let line_tokens = estimate_approx_tokens(&line);
        if !out.is_empty() && total_tokens + line_tokens > 200 {
            break;
        }
        total_tokens += line_tokens;
        out.push(line);
    }
    out
}

fn hy_mt2_style_tag(style: &str, source_text: &str, is_dialogue: bool) -> Option<&'static str> {
    if style.trim() == "ui_polite" {
        return Some("polite UI/documentation instruction in consistent respectful style");
    }
    if !is_dialogue
        && split_list_bullet_prefix(source_text).is_some()
        && !matches!(
            style.trim(),
            "novel" | "auto:novel" | "auto:casual" | "literal"
        )
    {
        return Some("concise technical changelog note in plain declarative style");
    }
    match style.trim() {
        "literal" => {
            Some("faithful literal translation preserving original meaning and sentence structure")
        }
        "auto:casual" => is_dialogue.then_some("natural casual dialogue"),
        "novel" | "auto:novel" => {
            is_dialogue.then(|| match crate::ai::detect_dialogue_register(source_text) {
                crate::ai::DialogueRegister::Polite => {
                    "natural polite colloquial dialogue preserving respectful tone"
                }
                crate::ai::DialogueRegister::Casual => {
                    "natural casual informal colloquial dialogue"
                }
                crate::ai::DialogueRegister::Neutral => "natural colloquial dialogue",
            })
        }
        _ => is_dialogue.then_some("natural colloquial dialogue"),
    }
}

fn builtin_ja_ko_novel_hints(
    _source_text: &str,
    _target_lang: &str,
) -> Vec<(&'static str, &'static str)> {
    // User-specific proper nouns and fandom terminology belong in the user Glossary rather than hardcoded defaults.
    Vec::new()
}

pub fn sanitize_page_title_context(title: &str) -> Option<String> {
    let mut collapsed = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("tb://") {
        return None;
    }
    for suffix in [
        " - Wikipedia",
        " — Wikipedia",
        " - Wikipédia",
        " — Wikipédia",
        " - 위키백과",
        " - 维基百科",
        " - 維基百科",
        " - GitHub",
        " — GitHub",
        " | GitHub",
        " | MDN",
        " - MDN",
        " - YouTube",
        " - Google Search",
        " - Google 검색",
    ] {
        if let Some(stripped) = collapsed.strip_suffix(suffix) {
            let s = stripped.trim();
            if s.chars().count() >= 2 {
                collapsed = s.to_string();
            }
        }
    }
    let clean = collapsed.trim();
    if clean.is_empty() {
        return None;
    }
    let clean_lower = clean.to_ascii_lowercase();
    if matches!(
        clean_lower.as_str(),
        "fluo" | "new tab" | "새 탭" | "untitled" | "blank" | "start" | "home" | "about:blank"
    ) {
        return None;
    }
    let clipped: String = clean.chars().take(80).collect();
    let has_word_char = clipped
        .chars()
        .any(|c| c.is_alphabetic());
    has_word_char.then(|| clipped.trim().to_string())
}

#[allow(dead_code)]
pub fn format_instruct_prompt_pair(
    source_text: &str,
    target_language: &str,
    style: &str,
    glossary: &[crate::ai::GlossaryRule],
    history: &[ContextPair],
) -> (String, String) {
    format_instruct_prompt_pair_with_topic(
        source_text,
        target_language,
        style,
        None,
        glossary,
        history,
    )
}

pub fn format_instruct_prompt_pair_with_topic(
    source_text: &str,
    target_language: &str,
    style: &str,
    page_title: Option<&str>,
    glossary: &[crate::ai::GlossaryRule],
    _history: &[ContextPair],
) -> (String, String) {
    let lang = normalize_target_language_for_hy_mt2(target_language);
    let is_dialogue = is_dialogue_segment(source_text);
    let is_novel = matches!(style.trim(), "novel" | "auto:novel");

    let style_rule = if is_novel {
        if is_dialogue {
            match crate::ai::detect_dialogue_register(source_text) {
                crate::ai::DialogueRegister::Polite => {
                    if lang == "Korean" {
                        "Translate as polite Korean dialogue ending in ~요/~네요/~습니다 (해요체/하십시오체).".to_string()
                    } else {
                        format!(
                            "Translate as polite dialogue preserving respectful register into {lang}."
                        )
                    }
                }
                crate::ai::DialogueRegister::Casual => {
                    if lang == "Korean" {
                        "Translate as informal Korean banmal dialogue (반말, 해체/해라체). Never end sentences with polite ~요 or ~습니다.".to_string()
                    } else {
                        format!("Translate as casual informal dialogue into {lang}.")
                    }
                }
                crate::ai::DialogueRegister::Neutral => {
                    format!("Translate as natural colloquial dialogue into {lang}.")
                }
            }
        } else if lang == "Korean" {
            "Translate as 3rd-person Korean novel narration ending in plain ~다/~했다 (해라체 평서형). Never use ~입니다/~습니다/~요 in narration.".to_string()
        } else {
            format!("Translate as plain 3rd-person narrative prose into {lang}.")
        }
    } else {
        hy_mt2_style_tag(style, source_text, is_dialogue)
            .unwrap_or("Translate accurately and naturally.")
            .to_string()
    };

    let has_markers = source_text.contains("[[") && source_text.contains("]]");
    let marker_rule = if has_markers {
        " Preserve markers like [[0|...]] and [[img0]] verbatim."
    } else {
        ""
    };

    let system_prompt = format!(
        "You are an expert literary translator into {lang}. {style_rule}{marker_rule} Output ONLY the translated text without any explanation, headers, or notes."
    );

    let builtin_hints = builtin_ja_ko_novel_hints(source_text, &lang);
    let mut term_pairs = Vec::new();
    for rule in glossary.iter().take(12) {
        let target = if rule.do_not_translate {
            rule.source.as_str()
        } else {
            rule.translation.as_str()
        };
        term_pairs.push(format!("{}={}", rule.source, target));
    }
    for (src, tgt) in builtin_hints {
        if !glossary.iter().any(|r| r.source == src) {
            term_pairs.push(format!("{src}={tgt}"));
        }
    }

    let clean_topic = page_title.and_then(sanitize_page_title_context).filter(|t| {
        !is_dialogue
            && source_text.chars().count() >= 8
            && !source_text
                .to_ascii_lowercase()
                .contains(&t.to_ascii_lowercase())
    });

    let mut prompt_sections = Vec::new();
    if let Some(topic) = clean_topic {
        prompt_sections.push(format!("Topic: {topic}"));
    }
    if !term_pairs.is_empty() {
        prompt_sections.push(format!("Glossary ({}):", term_pairs.join(", ")));
    }
    prompt_sections.push(format!("Translate into {lang}:\n{source_text}"));

    (system_prompt, prompt_sections.join("\n"))
}

#[allow(dead_code)]
pub fn format_single_prompt(
    source_text: &str,
    target_language: &str,
    style: &str,
    glossary: &[crate::ai::GlossaryRule],
    history: &[ContextPair],
) -> String {
    format_single_prompt_ext_with_topic(
        source_text,
        target_language,
        style,
        None,
        glossary,
        history,
        false,
    )
}

#[allow(dead_code)]
pub fn format_single_prompt_ext(
    source_text: &str,
    target_language: &str,
    style: &str,
    glossary: &[crate::ai::GlossaryRule],
    history: &[ContextPair],
    omit_marker_clause: bool,
) -> String {
    format_single_prompt_ext_with_topic(
        source_text,
        target_language,
        style,
        None,
        glossary,
        history,
        omit_marker_clause,
    )
}

pub fn format_single_prompt_ext_with_topic(
    source_text: &str,
    target_language: &str,
    style: &str,
    page_title: Option<&str>,
    glossary: &[crate::ai::GlossaryRule],
    history: &[ContextPair],
    omit_marker_clause: bool,
) -> String {
    let lang = normalize_target_language_for_hy_mt2(target_language);
    let mut parts = Vec::new();

    let is_dialogue = is_dialogue_segment(source_text);
    let style_clause = hy_mt2_style_tag(style, source_text, is_dialogue)
        .map(|tag| format!(" Style: [{tag}]."))
        .unwrap_or_default();
    let is_zh_pair = matches!(lang.as_str(), "Chinese" | "Traditional Chinese")
        || source_is_chinese(source_text);
    let use_zh_template = is_zh_pair && style_clause.is_empty();

    let builtin_hints = builtin_ja_ko_novel_hints(source_text, &lang);
    if !glossary.is_empty() || !builtin_hints.is_empty() {
        let mut ref_lines = Vec::with_capacity(glossary.len() + builtin_hints.len() + 1);
        ref_lines.push(if use_zh_template {
            "参考下面的翻译：".to_string()
        } else {
            "Reference the following translations:".to_string()
        });
        for rule in glossary.iter().take(12) {
            let target = if rule.do_not_translate {
                rule.source.as_str()
            } else {
                rule.translation.as_str()
            };
            if use_zh_template {
                ref_lines.push(format!("{} 翻译成 {}", rule.source, target));
            } else {
                ref_lines.push(format!("\"{}\" translates to \"{}\"", rule.source, target));
            }
        }
        for (src, tgt) in builtin_hints {
            if !glossary.iter().any(|r| r.source == src) {
                if use_zh_template {
                    ref_lines.push(format!("{src} 翻译成 {tgt}"));
                } else {
                    ref_lines.push(format!("\"{src}\" translates to \"{tgt}\""));
                }
            }
        }
        parts.push(ref_lines.join("\n"));
    }

    let clean_topic = page_title.and_then(sanitize_page_title_context).filter(|t| {
        !is_dialogue
            && source_text.chars().count() >= 8
            && !source_text
                .to_ascii_lowercase()
                .contains(&t.to_ascii_lowercase())
    });
    let mut bg_blocks = Vec::new();
    if let Some(ref topic) = clean_topic {
        if use_zh_template {
            bg_blocks.push(format!("主题：{topic}（仅作背景参考，切勿用标题词替换原文词汇）"));
        } else {
            bg_blocks.push(format!(
                "Topic: {topic} (genre/context hint only — do NOT replace source words with title words)"
            ));
        }
    }
    let bg_lines = select_background_pairs(source_text, history);
    bg_blocks.extend(bg_lines);
    let has_bg = !bg_blocks.is_empty();
    if has_bg {
        parts.push(format!(
            "{}\n{}",
            if use_zh_template {
                "[背景信息]"
            } else {
                "[Background Information]"
            },
            bg_blocks.join("\n")
        ));
    }

    let has_markers =
        !omit_marker_clause && source_text.contains("[[") && source_text.contains("]]");
    let has_link_markers = has_markers && source_text.contains('|');
    let has_img_markers = !omit_marker_clause && source_text.contains("[[img");

    if use_zh_template {
        let zh_lang = hy_mt2_zh_language_name(&lang);
        let marker_clause_zh = if has_link_markers && has_img_markers {
            "，原样保留 [[0|...]] 和 [[img0]] 标记"
        } else if has_link_markers {
            "，原样保留 [[0|...]] 标记"
        } else if has_img_markers {
            "，原样保留 [[img0]] 标记"
        } else if has_markers {
            "，原样保留 [[0|...]] 标记"
        } else {
            ""
        };
        if has_bg {
            parts.push(format!(
                "请参考上面提供的背景信息，将以下文本翻译为{zh_lang}{marker_clause_zh}，注意只需要输出翻译后的结果，不要额外解释：\n\n[原文]\n{source_text}"
            ));
        } else {
            parts.push(format!(
                "将以下文本翻译为{zh_lang}{marker_clause_zh}，注意只需要输出翻译后的结果，不要额外解释：\n\n{source_text}"
            ));
        }
    } else {
        let marker_clause = if has_link_markers && has_img_markers {
            ", preserving [[0|...]] and [[img0]] markers intact"
        } else if has_link_markers {
            ", preserving [[0|...]] markers intact"
        } else if has_img_markers {
            ", preserving [[img0]] markers intact"
        } else if has_markers {
            ", preserving [[0|...]] markers intact"
        } else {
            ""
        };
        if has_bg {
            parts.push(format!(
                "Translate the following segment into {lang}{marker_clause}, considering the background information, without additional explanation.{style_clause}\n\n[Source Text]\n{source_text}"
            ));
        } else {
            parts.push(format!(
                "Translate the following segment into {lang}{marker_clause}, without additional explanation.{style_clause}\n\n{source_text}"
            ));
        }
    }

    parts.join("\n\n")
}

pub fn silent_ellipsis_shortcut(source_text: &str) -> Option<String> {
    let trimmed = source_text.trim();
    match trimmed {
        "「……」" | "「…」" | "「・・・・・・」" | "「・・・」" | "\"...\"" | "“……”" => {
            Some("“……”".to_string())
        }
        "『……』" | "『…』" | "（……）" | "（…）" | "(...)" | "(……)" => {
            Some("‘……’".to_string())
        }
        "……" | "…" => Some("……".to_string()),
        _ => None,
    }
}

fn find_matching_double_bracket_close(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'[' {
            depth += 1;
            idx += 1;
        } else if bytes[idx] == b']' {
            if depth > 0 {
                depth -= 1;
                idx += 1;
            } else if idx + 1 < bytes.len() && bytes[idx + 1] == b']' {
                return Some(idx);
            } else {
                idx += 1;
            }
        } else {
            idx += 1;
        }
    }
    None
}

fn unwrap_inline_markers_for_shortcut(source_text: &str) -> String {
    if !source_text.contains("[[") || !source_text.contains("]]") {
        return source_text.to_string();
    }
    let mut out = String::with_capacity(source_text.len());
    let mut rest = source_text;
    while let Some(open) = rest.find("[[") {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        if let Some(close) = find_matching_double_bracket_close(after_open) {
            let inner = &after_open[..close];
            if inner.starts_with("img")
                && inner.len() > 3
                && inner[3..].chars().all(|c| c.is_ascii_digit())
            {
                // Skip standalone [[imgN]] placeholders
            } else if let Some((id_str, body)) = inner.split_once('|')
                && !id_str.trim().is_empty()
                && id_str.trim().chars().all(|c| c.is_ascii_digit())
            {
                out.push_str(body);
            } else {
                out.push_str(&rest[open..open + 2 + close + 2]);
            }
            rest = &after_open[close + 2..];
        } else {
            out.push_str(&rest[open..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

pub fn non_translatable_shortcut(source_text: &str) -> Option<String> {
    let trimmed = source_text.trim();
    if trimmed.is_empty() {
        return Some(source_text.to_string());
    }
    let unwrapped_buf;
    let check = if trimmed.contains("[[") && trimmed.contains("]]") {
        unwrapped_buf = unwrap_inline_markers_for_shortcut(trimmed);
        unwrapped_buf.trim()
    } else {
        trimmed
    };
    if check.is_empty() {
        return Some(source_text.to_string());
    }
    // 1. Pure numbers, dates, versions, punctuation, counters, symbols, or marker-only [[0|[1]]] (no alphabetic chars).
    if !check.chars().any(|c| c.is_alphabetic()) {
        return Some(source_text.to_string());
    }
    // 2. Single-token URLs, hex constants (0x...), or underscore identifiers without spaces (including wrapped [[0|id]]).
    if !check.contains(char::is_whitespace) {
        let lower = check.to_ascii_lowercase();
        if lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("mailto:")
            || lower.starts_with("ftp://")
        {
            return Some(source_text.to_string());
        }
        if let Some(hex_body) = lower.strip_prefix("0x")
            && !hex_body.is_empty()
            && hex_body.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Some(source_text.to_string());
        }
        if check.contains('_')
            && check
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/'))
        {
            return Some(source_text.to_string());
        }
    }
    if is_pure_cli_synopsis_syntax(check) {
        return Some(source_text.to_string());
    }
    None
}

fn is_pure_cli_synopsis_syntax(check: &str) -> bool {
    if check.len() < 40 || !check.chars().all(|c| c.is_ascii() || c == '…') {
        return false;
    }
    if check.contains(", ")
        || check.contains("? ")
        || check.contains("! ")
        || check.replace("...", "").contains(". ")
    {
        return false;
    }
    if check.matches('[').count() < 4 || check.matches(']').count() < 4 {
        return false;
    }
    let mut flag_count = 0usize;
    for tok in check.split_whitespace() {
        let t = tok.trim_start_matches(['[', '(']);
        if let Some(after_dash) = t.strip_prefix("--") {
            if after_dash.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
                flag_count += 1;
            }
        } else if let Some(after_single) = t.strip_prefix('-') {
            if !after_single.starts_with('-')
                && after_single
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic())
            {
                flag_count += 1;
            }
        }
    }
    if flag_count < 4 {
        return false;
    }
    let mut placeholder_count = 0usize;
    let mut rest = check;
    while let Some(open_idx) = rest.find('<') {
        let after_open = &rest[open_idx + 1..];
        let Some(close_idx) = after_open.find('>') else {
            break;
        };
        let inner = &after_open[..close_idx];
        if (2..=24).contains(&inner.len())
            && inner
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
        {
            placeholder_count += 1;
        }
        rest = &after_open[close_idx + 1..];
    }
    placeholder_count >= 3
}

pub fn already_in_target_language_shortcut(
    source_text: &str,
    target_language: &str,
) -> Option<String> {
    let trimmed = source_text.trim();
    if trimmed.is_empty() {
        return Some(source_text.to_string());
    }
    let norm_target = normalize_target_language_for_hy_mt2(target_language);
    let mut hangul = 0usize;
    let mut kana = 0usize;
    let mut hanzi = 0usize;
    let mut lower_latin = 0usize;
    let mut cyrillic = 0usize;
    let mut arabic = 0usize;
    let mut thai = 0usize;
    for ch in trimmed.chars() {
        match ch {
            '\u{AC00}'..='\u{D7A3}' | '\u{3131}'..='\u{318E}' => hangul += 1,
            '\u{3040}'..='\u{309F}' | '\u{30A0}'..='\u{30FF}' | '\u{FF65}'..='\u{FF9F}' => {
                kana += 1;
            }
            '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' => hanzi += 1,
            'a'..='z' => lower_latin += 1,
            '\u{0400}'..='\u{04FF}' => cyrillic += 1,
            '\u{0600}'..='\u{06FF}' => arabic += 1,
            '\u{0E00}'..='\u{0E7F}' => thai += 1,
            _ => {}
        }
    }
    let is_native = match norm_target.as_str() {
        "Korean" => {
            hangul >= 2
                && kana == 0
                && hanzi == 0
                && lower_latin == 0
                && cyrillic == 0
                && arabic == 0
                && thai == 0
        }
        "Japanese" => {
            kana >= 2
                && hangul == 0
                && lower_latin == 0
                && cyrillic == 0
                && arabic == 0
                && thai == 0
        }
        "Thai" => {
            thai >= 2
                && hangul == 0
                && kana == 0
                && hanzi == 0
                && lower_latin == 0
                && cyrillic == 0
                && arabic == 0
        }
        "Arabic" => {
            arabic >= 2
                && hangul == 0
                && kana == 0
                && hanzi == 0
                && lower_latin == 0
                && cyrillic == 0
                && thai == 0
        }
        _ => false,
    };
    is_native.then(|| source_text.to_string())
}

#[allow(dead_code)]
pub fn preprocess_novel_source_text(source_text: &str, style: &str) -> String {
    preprocess_source_text(source_text, "한국어", style)
}

fn strip_ipa_pronunciation_brackets(text: &str) -> String {
    if !text.contains('[') {
        return text.to_string();
    }
    const IPA_MARKERS: &[char] = &[
        'ʁ', 'ɛ', 'ʃ', 'ʒ', 'ɑ', 'ɔ', 'ø', 'œ', 'ɥ', 'ɲ', 'ŋ', 'ɪ', 'ʊ', 'ʌ', 'ə', 'θ', 'ð', 'ː',
        'ˈ', 'ˌ', 'ɡ', 'ʔ', 'ɾ', 'ç', 'ʝ', 'β', 'ɣ', 'χ', 'ħ', 'ʕ',
    ];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        if rest[open..].starts_with("[[") {
            out.push_str(&rest[..open + 2]);
            rest = &rest[open + 2..];
            continue;
        }
        let after = &rest[open + 1..];
        if let Some(close) = after.find(']') {
            let inner = &after[..close];
            let has_ipa = !inner.is_empty()
                && inner.chars().count() <= 40
                && !inner.contains('|')
                && inner.chars().any(|c| IPA_MARKERS.contains(&c));
            if has_ipa {
                out.push_str(rest[..open].trim_end_matches(' '));
                let tail = &after[close + 1..];
                if !out.is_empty()
                    && !out.ends_with(char::is_whitespace)
                    && !tail.is_empty()
                    && !tail.starts_with(char::is_whitespace)
                    && !tail.starts_with([',', '.', ';', ':', ')', '!', '?'])
                {
                    out.push(' ');
                }
                rest = tail;
                continue;
            }
        }
        out.push_str(&rest[..open + 1]);
        rest = after;
    }
    out.push_str(rest);
    out
}

fn unwrap_soft_wrapped_prose(text: &str) -> String {
    if !text.contains('\n') || has_structured_multiline_entries(text) || is_dialogue_segment(text) {
        return text.to_string();
    }
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() < 2 {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    for (idx, raw_line) in lines.iter().enumerate() {
        let trimmed = raw_line.trim();
        if idx == 0 {
            out.push_str(trimmed);
            continue;
        }
        let prev = out.trim_end();
        let prev_is_all_caps_heading = !prev.is_empty()
            && prev.chars().count() <= 40
            && prev.chars().any(|c| c.is_ascii_alphabetic())
            && !prev.chars().any(|c| c.is_ascii_lowercase());
        let prev_is_single_token = !prev.contains(' ') && prev.chars().count() < 24;
        let prev_ends_sentence = prev.ends_with([
            '.', '!', '?', ':', ';', '。', '！', '？', '”', '’', '」', '』', ')', ']',
        ]);
        let next_starts_continuation = trimmed
            .chars()
            .next()
            .is_some_and(|c| !matches!(c, '-' | '*' | '•' | '·' | '[' | '「' | '『'));
        let prev_was_prose = prev.contains(' ')
            && !prev_is_all_caps_heading
            && !prev_is_single_token
            && !prev_ends_sentence;
        if prev_was_prose && next_starts_continuation && !trimmed.is_empty() {
            out.push(' ');
            out.push_str(trimmed);
        } else {
            out.push('\n');
            out.push_str(trimmed);
        }
    }
    out
}

fn unwrap_markdown_links_for_translation(text: &str) -> String {
    if !text.contains('[') || (!text.contains("](http://") && !text.contains("](https://")) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        if rest[open..].starts_with("[[") {
            out.push_str(&rest[..open + 2]);
            rest = &rest[open + 2..];
            continue;
        }
        let after_open = &rest[open + 1..];
        let mut depth = 1usize;
        let mut mid_close: Option<usize> = None;
        for (idx, ch) in after_open.char_indices() {
            match ch {
                '[' => depth += 1,
                ']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        mid_close = Some(idx);
                        break;
                    }
                }
                '\n' => break,
                _ => {}
            }
        }
        if let Some(close_idx) = mid_close {
            let tail = &after_open[close_idx + 1..];
            if (tail.starts_with("(http://") || tail.starts_with("(https://"))
                && let Some(url_close) = tail.find(')')
            {
                let label = after_open[..close_idx].trim();
                let url = &tail[1..url_close];
                if !label.is_empty() && !url.contains(char::is_whitespace) {
                    let already_parenthesized = rest[..open].trim_end().ends_with('(')
                        && tail[url_close + 1..].trim_start().starts_with(')');
                    out.push_str(&rest[..open]);
                    out.push_str(label);
                    if already_parenthesized {
                        out.push_str(": ");
                        out.push_str(url);
                    } else {
                        out.push_str(" (");
                        out.push_str(url);
                        out.push(')');
                    }
                    rest = &tail[url_close + 1..];
                    continue;
                }
            }
        }
        out.push_str(&rest[..open + 1]);
        rest = after_open;
    }
    out.push_str(rest);
    out
}

fn normalize_tight_dashes_for_translation(text: &str) -> String {
    if !text.contains('—') {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 8);
    let mut i = 0usize;
    let mut in_backticks = false;
    let mut marker_depth = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '`' {
            in_backticks = !in_backticks;
            out.push(ch);
            i += 1;
            continue;
        }
        if !in_backticks {
            if ch == '[' && i + 1 < chars.len() && chars[i + 1] == '[' {
                marker_depth += 1;
                out.push_str("[[");
                i += 2;
                continue;
            }
            if ch == ']' && marker_depth > 0 && i + 1 < chars.len() && chars[i + 1] == ']' {
                marker_depth -= 1;
                out.push_str("]]");
                i += 2;
                continue;
            }
        }
        if !in_backticks && marker_depth == 0 && ch == '—' {
            let prev_is_em = i > 0 && chars[i - 1] == '—';
            let next_is_em = i + 1 < chars.len() && chars[i + 1] == '—';
            if !prev_is_em && !next_is_em {
                let prev_needs_space = out
                    .chars()
                    .last()
                    .is_some_and(|p| !p.is_whitespace() && p != '\n');
                if prev_needs_space {
                    out.push(' ');
                }
                out.push('—');
                if let Some(&nxt) = chars.get(i + 1) {
                    if !nxt.is_whitespace() && nxt != '\n' {
                        out.push(' ');
                    }
                }
                i += 1;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn normalize_japanese_modern_kana_titles(text: &str) -> String {
    if !text.contains('『') || !has_cjk_or_kana(text) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open_title) = rest.find('『') {
        out.push_str(&rest[..open_title]);
        let after_title = &rest[open_title + '『'.len_utf8()..];
        if let Some(close_title) = after_title.find('』') {
            let old_title = &after_title[..close_title];
            let old_chars = old_title.chars().count();
            let old_has_kana = old_title
                .chars()
                .any(|c| ('\u{3040}'..='\u{30FF}').contains(&c));
            let after_close_title = &after_title[close_title + '』'.len_utf8()..];
            if old_chars >= 1
                && old_chars <= 24
                && !old_title.contains('\n')
                && old_has_kana
                && (after_close_title.starts_with('（') || after_close_title.starts_with('('))
            {
                let open_p = after_close_title.chars().next().unwrap();
                let close_p = if open_p == '（' { '）' } else { ')' };
                let after_open_p = &after_close_title[open_p.len_utf8()..];
                if let Some(close_p_idx) = after_open_p.find(close_p) {
                    let inner = &after_open_p[..close_p_idx];
                    if !inner.contains('\n') {
                        let inner_trim = inner.trim();
                        let modern_body = [
                            "新仮名:",
                            "新仮名：",
                            "現代仮名遣い:",
                            "現代仮名遣い：",
                        ]
                        .iter()
                        .find_map(|pfx| inner_trim.strip_prefix(pfx));
                        if let Some(body) = modern_body {
                            let (modern_raw, trailing) =
                                if let Some((m, r)) = body.split_once('、') {
                                    (m, Some(r))
                                } else if let Some((m, r)) = body.split_once(',') {
                                    (m, Some(r))
                                } else {
                                    (body, None)
                                };
                            let modern = modern_raw.trim();
                            let m_chars = modern.chars().count();
                            if m_chars >= 1
                                && m_chars <= 24
                                && !modern.contains(['（', '）', '(', ')', '『', '』'])
                            {
                                out.push('『');
                                out.push_str(modern);
                                out.push('』');
                                if let Some(rem) = trailing {
                                    let rem_t = rem.trim();
                                    if !rem_t.is_empty() {
                                        out.push(open_p);
                                        out.push_str(rem_t);
                                        out.push(close_p);
                                    }
                                }
                                rest = &after_open_p[close_p_idx + close_p.len_utf8()..];
                                continue;
                            }
                        }
                    }
                }
            }
        }
        out.push('『');
        rest = after_title;
    }
    out.push_str(rest);
    out
}

fn strip_japanese_hiragana_reading_glosses(text: &str) -> String {
    if (!text.contains('（') && !text.contains('(')) || !has_cjk_or_kana(text) {
        return text.to_string();
    }
    let is_kanji_or_title_close = |c: char| {
        ('\u{4E00}'..='\u{9FFF}').contains(&c)
            || ('\u{3400}'..='\u{4DBF}').contains(&c)
            || matches!(c, '』' | '」' | '》')
    };
    let is_pure_hiragana_reading = |seg: &str| {
        let trimmed = seg.trim();
        let no_sp: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
        let count = no_sp.chars().count();
        let hira_cnt = no_sp
            .chars()
            .filter(|c| ('\u{3040}'..='\u{309F}').contains(c))
            .count();
        count >= 2
            && count <= 24
            && hira_cnt >= 2
            && no_sp
                .chars()
                .all(|c| ('\u{3040}'..='\u{309F}').contains(&c) || matches!(c, 'ー' | '・' | '〜' | '～'))
    };

    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let next_open = rest
            .char_indices()
            .find(|&(_, c)| c == '（' || c == '(')
            .map(|(i, c)| (i, c));
        let Some((open_idx, open_ch)) = next_open else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..open_idx]);
        let close_ch = if open_ch == '（' { '）' } else { ')' };
        let after_open = &rest[open_idx + open_ch.len_utf8()..];
        let prev_is_headword = out.chars().last().is_some_and(is_kanji_or_title_close);
        if prev_is_headword
            && let Some(close_idx) = after_open.find(close_ch)
            && !after_open[..close_idx].contains('\n')
        {
            let inner = &after_open[..close_idx];
            if inner.contains('、') || is_pure_hiragana_reading(inner) {
                let parts: Vec<&str> = inner.split('、').collect();
                let mut kept = Vec::new();
                let mut removed_any = false;
                for p in parts {
                    if is_pure_hiragana_reading(p) {
                        removed_any = true;
                    } else if !p.trim().is_empty() {
                        kept.push(p.trim());
                    }
                }
                if removed_any {
                    if !kept.is_empty() {
                        out.push(open_ch);
                        out.push_str(&kept.join("、"));
                        out.push(close_ch);
                    }
                    rest = &after_open[close_idx + close_ch.len_utf8()..];
                    continue;
                }
            }
        }
        out.push(open_ch);
        rest = after_open;
    }
    out
}

fn strip_wiki_pronunciation_parens(text: &str) -> String {
    if !text.contains("(,") && !text.contains("( ") && !text.contains('(') {
        return text.to_string();
    }
    const IPA_CHARS: &[char] = &[
        'ʁ', 'ɛ', 'ʃ', 'ʒ', 'ɑ', 'ɔ', 'ø', 'œ', 'ɥ', 'ɲ', 'ŋ', 'ɪ', 'ʊ', 'ʌ', 'ə', 'θ', 'ð', 'ː',
        'ˈ', 'ˌ', 'ɡ', 'ʔ', 'ɾ', 'ç', 'ʝ', 'β', 'ɣ', 'χ', 'ħ', 'ʕ',
    ];
    let is_respelling_head = |raw_head: &str| -> bool {
        let starts_with_gap = raw_head.starts_with(',') || raw_head.starts_with(' ');
        let trimmed = raw_head.trim_start_matches([',', ' ']).trim();
        if trimmed.is_empty() || trimmed.len() > 42 || trimmed.contains(' ') {
            return false;
        }
        let has_ipa = trimmed.chars().any(|c| IPA_CHARS.contains(&c));
        if has_ipa {
            return true;
        }
        if starts_with_gap && trimmed.contains('-') {
            let has_upper_syllable = trimmed.split('-').any(|seg| {
                seg.len() >= 2 && seg.chars().all(|c| c.is_ascii_uppercase())
            });
            let has_lower_syllable = trimmed.split('-').any(|seg| {
                seg.len() >= 2 && seg.chars().any(|c| c.is_ascii_lowercase())
            });
            return has_upper_syllable && has_lower_syllable;
        }
        false
    };
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('(') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        if let Some(close) = after.find(')')
            && !after[..close].contains('\n')
            && !after[..close].contains('(')
        {
            let inner = &after[..close];
            if let Some((head, tail_inner)) = inner.split_once(';') {
                if is_respelling_head(head) {
                    let clean_tail = tail_inner.trim();
                    if !clean_tail.is_empty() {
                        out.push('(');
                        out.push_str(clean_tail);
                        out.push(')');
                    }
                    rest = &after[close + 1..];
                    continue;
                }
            } else if is_respelling_head(inner) {
                if out.ends_with(' ') {
                    let tail_after = &after[close + 1..];
                    if tail_after.starts_with([' ', ',', '.', ';', ':', '!', '?']) {
                        out.pop();
                    }
                }
                rest = &after[close + 1..];
                continue;
            }
        }
        out.push('(');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn normalize_all_caps_legal_prose(text: &str) -> String {
    if text.contains("[[") || text.contains('`') || text.contains("http") {
        return text.to_string();
    }
    let mut alpha_cnt = 0usize;
    let mut upper_cnt = 0usize;
    for ch in text.chars() {
        if ch.is_ascii_alphabetic() {
            alpha_cnt += 1;
            if ch.is_ascii_uppercase() {
                upper_cnt += 1;
            }
        }
    }
    if alpha_cnt < 80 || upper_cnt * 10 < alpha_cnt * 9 {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut cap_next = true;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < text.len() {
        let ch = text[i..].chars().next().unwrap();
        if ch.is_ascii_alphabetic() {
            let start = i;
            while i < text.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            let word = &text[start..i];
            let no_vowel_acronym = (2..=4).contains(&word.len())
                && !word
                    .bytes()
                    .any(|b| matches!(b, b'A' | b'E' | b'I' | b'O' | b'U' | b'Y'));
            if no_vowel_acronym {
                out.push_str(word);
                cap_next = false;
            } else {
                for (k, wch) in word.chars().enumerate() {
                    if k == 0 && cap_next {
                        out.push(wch.to_ascii_uppercase());
                    } else {
                        out.push(wch.to_ascii_lowercase());
                    }
                }
                cap_next = false;
            }
        } else {
            out.push(ch);
            if matches!(ch, '.' | '!' | '?' | '\n') {
                cap_next = true;
            }
            i += ch.len_utf8();
        }
    }
    out
}

pub fn preprocess_source_text(source_text: &str, target_language: &str, _style: &str) -> String {
    let norm_target = normalize_target_language_for_hy_mt2(target_language);
    let mut s = source_text
        .replace('\u{00A0}', " ")
        .replace('\u{202F}', " ");
    while s.contains(", )") {
        s = s.replace(", )", ")");
    }
    if s.contains(" , )") {
        s = s.replace(" , )", ")");
    }
    if let Some((_, body)) = split_list_bullet_prefix(&s)
        && !s.contains('\n')
    {
        if let Some((_, rest)) = split_changelog_scope_prefix(body) {
            s = rest.to_string();
        } else {
            s = body.to_string();
        }
    }
    s = strip_ipa_pronunciation_brackets(&s);
    s = strip_wiki_pronunciation_parens(&s);
    s = unwrap_markdown_links_for_translation(&s);
    s = unwrap_soft_wrapped_prose(&s);
    s = normalize_tight_dashes_for_translation(&s);
    s = normalize_all_caps_legal_prose(&s);

    if norm_target != "Japanese" {
        s = normalize_japanese_modern_kana_titles(&s);
        s = strip_japanese_hiragana_reading_glosses(&s);
        // Generic Japanese homograph & particle disambiguation for compact 1.8B models.
        s = s
            .replace("人気が少ない", "人の気配が少ない")
            .replace("人気がない", "人の気配がない")
            .replace("文書をご注意ください", "文書をご参照ください");
    }

    s
}

fn strip_tagged_block(mut s: String, open_tag: &str, close_tag: &str) -> String {
    loop {
        let Some(start) = s.find(open_tag) else {
            break;
        };
        let content_start = start + open_tag.len();
        if let Some(rel_end) = s[content_start..].find(close_tag) {
            let end = content_start + rel_end + close_tag.len();
            s.replace_range(start..end, "");
        } else {
            s.truncate(start);
            break;
        }
    }
    if let Some(end_idx) = s.rfind(close_tag) {
        s = s[end_idx + close_tag.len()..].to_string();
    }
    s
}

pub fn clean_general_slm_output(source_text: &str, raw: &str) -> String {
    let mut s = raw.to_string();
    s = strip_tagged_block(s, "<think>", "</think>");
    s = strip_tagged_block(s, "<thought>", "</thought>");
    s = strip_tagged_block(s, "<|channel>thought", "<channel|>");
    if !source_text.contains("<context>") {
        s = strip_tagged_block(s, "<context>", "</context>");
    }
    if !source_text.contains("<source>") {
        s = s.replace("<source>", "").replace("</source>", "");
    }

    for stop in [
        "<|im_start|>",
        "<|turn>",
        "<start_of_turn>",
        "<|endoftext|>",
        "<｜hy_User｜>",
    ] {
        if let Some(pos) = s.find(stop) {
            s.truncate(pos);
        }
    }
    for tok in [
        "<|im_end|>",
        "<turn|>",
        "<end_of_turn>",
        "<｜hy_place▁holder▁no▁2｜>",
        "<｜hy_EOT｜>",
        "<｜hy_Assistant｜>",
        "<｜hy_begin▁of▁sentence｜>",
        "<｜hy_end▁of▁sentence｜>",
        "[|endofturn|]",
        "<|eot_id|>",
    ] {
        if s.contains(tok) {
            s = s.replace(tok, "");
        }
    }

    // Strip leaked prompt metadata lines (e.g. [Background Information], [Source Text], [출처 텍스트], `a -> b`).
    let src_has_arrow = source_text.contains("->");
    let src_lower_all = source_text.to_ascii_lowercase();
    let mut kept_lines = Vec::new();
    for line in s.lines() {
        let lt = line.trim();
        let ll = lt.to_ascii_lowercase();
        let is_leaked_meta = [
            "[background information]",
            "[source text]",
            "[출처 텍스트]",
            "[원문 텍스트]",
            "[배경 정보]",
        ]
        .iter()
        .any(|m| ll == *m && !src_lower_all.contains(m))
            || (ll.starts_with("topic:") && !src_lower_all.contains("topic:"))
            || (!src_has_arrow && lt.contains(" -> "));
        if is_leaked_meta {
            continue;
        }
        kept_lines.push(line);
    }
    let mut out = kept_lines.join("\n").trim().to_string();
    let src_trim = source_text.trim();
    let src_lower = src_trim.to_ascii_lowercase();
    let src_has_outer_quote = matches!(
        (src_trim.chars().next(), src_trim.chars().last()),
        (Some('"'), Some('"'))
            | (Some('\''), Some('\''))
            | (Some('“'), Some('”'))
            | (Some('「'), Some('」'))
            | (Some('『'), Some('』'))
    );

    for _ in 0..2 {
        let before = out.clone();
        if !src_trim.contains("```") && out.starts_with("```") {
            if let Some(after_open) = out.strip_prefix("```") {
                let body = if let Some(nl) = after_open.find('\n') {
                    &after_open[nl + 1..]
                } else {
                    after_open
                };
                let body = body.trim_end();
                let body = body.strip_suffix("```").unwrap_or(body);
                out = body.trim().to_string();
            }
        }

        for prefix in [
            "here is the translation:",
            "here's the translation:",
            "translated text:",
            "korean translation:",
            "english translation:",
            "japanese translation:",
            "chinese translation:",
            "translation:",
            "translated:",
            "번역 결과:",
            "번역문:",
            "번역:",
            "翻訳:",
            "訳文:",
            "译文:",
            "翻译:",
        ] {
            if src_lower.starts_with(prefix) {
                continue;
            }
            let lower_out = out.to_ascii_lowercase();
            if let Some(rest_start) = lower_out
                .starts_with(prefix)
                .then_some(prefix.len())
                .filter(|&len| out.is_char_boundary(len))
            {
                out = out[rest_start..].trim().to_string();
                break;
            }
        }

        if !src_has_outer_quote {
            for (open, close) in [('"', '"'), ('\'', '\''), ('“', '”'), ('「', '」'), ('『', '』')] {
                if out.starts_with(open)
                    && out.ends_with(close)
                    && out.len() >= open.len_utf8() + close.len_utf8()
                {
                    let inner = &out[open.len_utf8()..out.len() - close.len_utf8()];
                    if !inner.contains(open) && !inner.contains(close) {
                        out = inner.trim().to_string();
                        break;
                    }
                }
            }
        }

        if out == before {
            break;
        }
    }

    out.trim().to_string()
}

pub fn clean_output_for_family(family: ModelFamily, source_text: &str, raw: &str) -> String {
    match family {
        ModelFamily::HyMt2 | ModelFamily::HyMt3 => clean_hy_mt2_output_for_source(source_text, raw),
        ModelFamily::Qwen35 | ModelFamily::Gemma4 => clean_general_slm_output(source_text, raw),
    }
}

pub fn pack_short_paragraphs(items: &[(String, String, String)]) -> Vec<Vec<(String, String)>> {
    let mut batches: Vec<Vec<(String, String)>> = Vec::new();
    let mut current: Vec<(String, String)> = Vec::new();
    let mut current_chars = 0usize;

    for (key, text, kind) in items {
        let trimmed = text.trim();
        let char_len = trimmed.chars().count();
        let eligible = kind == "paragraph"
            && !trimmed.is_empty()
            && !trimmed.contains('\n')
            && char_len <= 95
            && !trimmed.contains("<p0>");
        if !eligible {
            if !current.is_empty() {
                batches.push(std::mem::take(&mut current));
                current_chars = 0;
            }
            batches.push(vec![(key.clone(), text.clone())]);
            continue;
        }
        if !current.is_empty() && (current.len() >= 4 || current_chars + char_len > 200) {
            batches.push(std::mem::take(&mut current));
            current_chars = 0;
        }
        current.push((key.clone(), text.clone()));
        current_chars += char_len;
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

pub fn unpack_short_paragraph_batch(
    sources: &[String],
    raw_output: &str,
    norm_target: &str,
    family: ModelFamily,
    dnt_terms: &[&str],
) -> Option<Vec<String>> {
    if sources.is_empty() {
        return Some(Vec::new());
    }
    let cleaned_full = clean_output_for_family(family, "", raw_output);
    let mut out = Vec::with_capacity(sources.len());
    let mut cursor = 0usize;
    for (idx, src) in sources.iter().enumerate() {
        let open_tag = format!("<p{idx}>");
        let close_tag = format!("</p{idx}>");
        let rel_open = cleaned_full[cursor..].find(&open_tag)?;
        let body_start = cursor + rel_open + open_tag.len();
        let rel_close = cleaned_full[body_start..].find(&close_tag)?;
        let body_end = body_start + rel_close;
        let body = cleaned_full[body_start..body_end].trim();
        if body.is_empty() {
            return None;
        }
        let poll = inspect_translation_pollution(family, src, body, body, norm_target, dnt_terms);
        if poll.markers_corrupted || poll.meta_leaked || poll.excess_ja_cjk_residue {
            return None;
        }
        out.push(body.to_string());
        cursor = body_end + close_tag.len();
    }
    let extra_tag = format!("<p{}>", sources.len());
    if cleaned_full[cursor..].contains(&extra_tag) {
        return None;
    }
    Some(out)
}

pub fn clean_hy_mt2_output(raw: &str) -> String {
    clean_hy_mt2_output_for_source("", raw)
}

pub fn clean_hy_mt2_output_for_source(source_text: &str, raw: &str) -> String {
    let mut s = raw
        .replace("<｜hy_place▁holder▁no▁2｜>", "")
        .replace("<｜hy_EOT｜>", "")
        .replace("<｜hy_Assistant｜>", "")
        .replace("<｜hy_begin▁of▁sentence｜>", "")
        .replace("<｜hy_end▁of▁sentence｜>", "")
        .replace("<|im_end|>", "")
        .replace("<|eot_id|>", "")
        .replace("<end_of_turn>", "")
        .replace("[|endofturn|]", "");
    if let Some(end_think) = s.find("</think>") {
        s = s[end_think + "</think>".len()..].to_string();
    }

    for marker in [
        "[출처 텍스트]",
        "[Source Text]",
        "[원문 텍스트]",
        "[원본 텍스트]",
        "[原文]",
        "[번역 결과]",
        "[번역문]",
        "[译文]",
    ] {
        if let Some(pos) = s.rfind(marker) {
            let after = s[pos + marker.len()..].trim();
            if !after.is_empty() {
                s = after.to_string();
                break;
            }
        }
    }

    // Remove prompt-template headers, glossary echoes, or background pair echoes across languages.
    let src_has_arrow = source_text.contains("->") || source_text.contains('→');
    let mut kept_lines = Vec::new();
    let mut last_arrow_rhs: Option<String> = None;
    for line in s.lines() {
        let mut l = line.trim();
        let lower = l.to_ascii_lowercase();
        let is_dynamic_meta_header = l.starts_with('[')
            && l.ends_with(']')
            && !source_text.contains(l)
            && [
                "에 대한 설명]",
                "에 대한 번역]",
                "에 관한 설명]",
                "의 설명]",
                "의 번역]",
                "번역 결과]",
            ]
            .iter()
            .any(|suf| l.ends_with(suf));
        if is_dynamic_meta_header
            || lower.starts_with("style:")
            || lower.starts_with("note:")
            || lower.starts_with("topic:")
            || l.starts_with("主题：")
            || l.starts_with("主题:")
            || l.starts_with("主题为")
            || l.starts_with("主題為")
            || l.starts_with("主題：")
            || l.starts_with("主題:")
            || l.starts_with("トピック：")
            || l.starts_with("トピック:")
            || l.starts_with("背景信息：")
            || l.starts_with("背景信息:")
            || l.starts_with("背景資訊：")
            || l.starts_with("背景資訊:")
            || l.starts_with("背景情報：")
            || l.starts_with("背景情報:")
            || l.starts_with("주제:")
            || l.starts_with("주제：")
            || l == "[원본 텍스트]"
            || l == "[원문 텍스트]"
            || lower == "[source text]"
            || l.starts_with("원본 텍스트:")
            || lower.starts_with("translate the following segment")
            || lower.starts_with("output only")
            || lower.starts_with("reference the following translations")
            || lower.starts_with("mandatory glossary")
            || lower.starts_with("glossary (")
            || lower.contains("translates to \"")
            || l.starts_with("参考下面的翻译")
            || l.starts_with("다음 번역을 참고")
            || l.contains("으로 번역할 것")
            || l.contains("로 번역할 것")
            || l.contains("으로 번역 할 것")
            || l.contains("로 번역 할 것")
            || l.contains("으로 번역하십시오")
            || l.contains("로 번역하십시오")
            || l.contains("do not translate")
        {
            continue;
        }
        for header in [
            "[Source Text]",
            "[출처 텍스트]",
            "[원문 텍스트]",
            "[원본 텍스트]",
            "[원문]",
            "[原文]",
            "[Background Information]",
            "[배경 정보]",
            "배경 정보:",
            "배경 정보：",
            "[背景信息]",
            "背景信息：",
            "背景信息:",
            "[背景情報]",
            "[背景資訊]",
            "背景資訊：",
            "背景資訊:",
            "[参考情報]",
            "[參考資訊]",
            "[背景 정보]",
            "[배경信息]",
            "[Translation]",
            "[번역 결과]",
            "[번역문]",
            "[译文]",
            "[譯文]",
            "[訳文]",
            "[翻訳]",
            "译文：",
            "译文:",
            "譯文：",
            "譯文:",
            "翻譯結果：",
            "翻譯結果:",
            "翻訳結果：",
            "翻訳結果:",
            "翻訳：",
            "翻訳:",
            "翻译结果：",
            "翻译结果:",
            "日本語訳：",
            "日本語訳:",
            "日本語翻訳：",
            "日本語翻訳:",
            "Translate into Korean:",
            "Korean translation:",
            "English translation:",
            "Japanese translation:",
            "Chinese translation:",
            "Translation:",
        ] {
            if let Some(rest) = l.strip_prefix(header) {
                l = rest.trim();
            }
        }
        if l.is_empty() {
            continue;
        }
        // Drop echoed history mapping lines ("A -> B" or "A → B") when the model dumps [Background Information]
        // and the source text itself does not use arrow notation.
        if !src_has_arrow && (l.contains(" -> ") || l.contains(" → ")) {
            if let Some((_, rhs)) = l.rsplit_once(" -> ").or_else(|| l.rsplit_once(" → ")) {
                let rhs_clean = rhs.trim();
                if !rhs_clean.is_empty() && !rhs_clean.contains("[배경 정보]") {
                    last_arrow_rhs = Some(rhs_clean.to_string());
                }
            }
            continue;
        }
        kept_lines.push(l.to_string());
    }
    if kept_lines.is_empty() {
        if let Some(fallback_rhs) = last_arrow_rhs {
            return fallback_rhs;
        }
        return s.trim().to_string();
    }
    kept_lines.join("\n").trim().to_string()
}

pub fn strip_echoed_history_translations(raw: &str, history: &[ContextPair]) -> String {
    let mut s = raw.trim().to_string();
    if s.is_empty() || history.is_empty() {
        return s;
    }
    let recent_tgts: Vec<String> = history
        .iter()
        .rev()
        .take(6)
        .filter_map(|p| p.translation.as_deref())
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    if recent_tgts.is_empty() {
        return s;
    }
    // 1. Drop any echoed line that matches or is a substantial substring of a previous translation
    let kept_lines: Vec<&str> = s
        .lines()
        .map(str::trim)
        .filter(|line| {
            if line.is_empty() {
                return false;
            }
            let l_chars = line.chars().count();
            if l_chars >= 10
                && recent_tgts
                    .iter()
                    .any(|prev| prev == line || prev.lines().any(|pl| pl.trim() == *line))
            {
                return false;
            }
            if l_chars >= 18
                && recent_tgts.iter().any(|prev| {
                    prev.chars().count() >= 14
                        && (prev == line || prev.contains(line) || line.starts_with(prev.as_str()))
                })
            {
                return false;
            }
            true
        })
        .collect();
    if !kept_lines.is_empty() {
        s = kept_lines.join("\n").trim().to_string();
    }
    // 2. Strip any echoed prefix from recent translations (even when concatenated on the same line)
    for _ in 0..3 {
        let mut stripped = false;
        for prev in &recent_tgts {
            if prev.chars().count() < 14 {
                continue;
            }
            if s.starts_with(prev.as_str()) && s.len() > prev.len() + 6 {
                s = s[prev.len()..].trim().to_string();
                stripped = true;
                break;
            }
            // Also check individual sentences from `prev` (>= 20 chars)
            for sent in prev.split_inclusive(['.', '!', '?', '…']) {
                let st = sent.trim();
                if st.chars().count() >= 20 && s.starts_with(st) && s.len() > st.len() + 6 {
                    s = s[st.len()..].trim().to_string();
                    stripped = true;
                    break;
                }
            }
            if stripped {
                break;
            }
        }
        if !stripped {
            break;
        }
    }
    s
}

fn normalize_echo_cmp(text: &str) -> String {
    text.trim()
        .trim_matches(|c: char| {
            matches!(c, '"' | '“' | '”' | '‘' | '’' | '「' | '」' | '『' | '』')
        })
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn split_clauses_for_echo_check(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    for (idx, ch) in text.char_indices() {
        let is_delim = if ch == '.' {
            let prev_digit = idx > 0 && bytes[idx - 1].is_ascii_digit();
            let next_digit = idx + 1 < bytes.len() && bytes[idx + 1].is_ascii_digit();
            !(prev_digit && next_digit)
        } else {
            matches!(ch, '!' | '?' | '。' | '…' | '\n')
        };
        if is_delim {
            let part = normalize_echo_cmp(&text[start..idx]);
            if !part.is_empty() {
                out.push(part);
            }
            start = idx + ch.len_utf8();
        }
    }
    if start < text.len() {
        let tail = normalize_echo_cmp(&text[start..]);
        if !tail.is_empty() {
            out.push(tail);
        }
    }
    out
}

pub fn has_history_echo_in_translation(
    source_text: &str,
    candidate: &str,
    history: &[ContextPair],
) -> bool {
    if history.is_empty() || candidate.trim().is_empty() {
        return false;
    }
    let src_t = source_text.trim();
    let src_prefix: String = src_t.chars().take(16).collect();
    let recent_tgts: Vec<&str> = history
        .iter()
        .rev()
        .take(6)
        .filter(|pair| {
            let prev_src = pair.source.trim();
            if prev_src.is_empty() || prev_src == src_t {
                return false;
            }
            if src_prefix.chars().count() >= 16 && prev_src.starts_with(&src_prefix) {
                return false;
            }
            if prev_src.chars().count() >= 8 && src_t.contains(prev_src) {
                return false;
            }
            if src_t.chars().count() >= 8 && prev_src.contains(src_t) {
                return false;
            }
            true
        })
        .filter_map(|pair| pair.translation.as_deref())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();
    if recent_tgts.is_empty() {
        return false;
    }
    let src_norm = normalize_echo_cmp(source_text);
    let cand_norm = normalize_echo_cmp(candidate);
    let cand_lines: Vec<String> = candidate
        .lines()
        .map(normalize_echo_cmp)
        .filter(|l| !l.is_empty())
        .collect();
    for prev_tgt in recent_tgts {
        let prev_lines: Vec<String> = prev_tgt
            .lines()
            .map(normalize_echo_cmp)
            .filter(|l| !l.is_empty())
            .collect();
        let prev_full = normalize_echo_cmp(prev_tgt);
        for cl in &cand_lines {
            let cl_chars = cl.chars().count();
            if cl_chars >= 7
                && (cand_lines.len() >= 2 || cl_chars >= 12)
                && !src_norm.contains(cl.as_str())
                && (prev_full == *cl || prev_lines.iter().any(|pl| pl == cl))
            {
                return true;
            }
        }
        for clause in split_clauses_for_echo_check(prev_tgt) {
            if clause.chars().count() >= 14
                && cand_norm.contains(clause.as_str())
                && !src_norm.contains(clause.as_str())
            {
                return true;
            }
        }
    }
    false
}

fn has_korean_final_consonant(c: char) -> bool {
    let code = c as u32;
    if !(0xAC00..=0xD7A3).contains(&code) {
        return false;
    }
    (code - 0xAC00) % 28 != 0
}

fn has_korean_ss_batchim(c: char) -> bool {
    let code = c as u32;
    if !(0xAC00..=0xD7A3).contains(&code) {
        return false;
    }
    (code - 0xAC00) % 28 == 20
}

fn is_korean_ida_verb_stem_before_gido(stem_with_i: &str) -> bool {
    let trimmed = stem_with_i.trim_end();
    if !trimmed.ends_with('이') {
        return false;
    }
    const LONG_IDA_VERBS: &[&str] = &[
        "움직이", "기울이", "망설이", "속삭이", "반짝이", "출렁이", "깜빡이", "들먹이",
        "설레이", "덧붙이",
    ];
    if LONG_IDA_VERBS.iter().any(|stem| trimmed.ends_with(stem)) {
        return true;
    }
    const SHORT_IDA_VERBS: &[&str] = &[
        "보이", "쓰이", "모이", "줄이", "늘이", "높이", "죽이", "먹이", "속이", "녹이",
        "끓이", "붙이", "숙이", "섞이", "묶이", "꺾이", "쌓이", "놓이", "짜이", "트이",
        "끼이", "치이", "고이", "조이", "죄이", "데이", "베이", "패이", "메이", "매이",
    ];
    SHORT_IDA_VERBS.iter().any(|stem| {
        if let Some(before) = trimmed.strip_suffix(stem) {
            before.is_empty()
                || before
                    .chars()
                    .next_back()
                    .is_none_or(|c| !('\u{AC00}'..='\u{D7A3}').contains(&c))
                || (*stem == "보이" && before.ends_with(['돋', '선', '내', '엿']))
        } else {
            false
        }
    })
}

fn is_korean_hada_adjective_stem(prefix: &str) -> bool {
    const HADA_ADJ_MULTI_STEMS: &[&str] = &[
        "불가능", "불충분", "불안전", "불안정", "불완전", "불가피", "불분명", "불확실", "불적절",
        "부적절", "부적합", "부정확", "불편", "불리", "필요", "가능", "중요", "강력", "복잡",
        "정확", "단순", "간단", "명확", "분명", "명백", "적절", "적합", "유효", "무효", "안전",
        "안정", "완벽", "완전", "충분", "부족", "유명", "다양", "동일", "유사", "비슷", "독특",
        "고유", "특이", "특별", "투명", "엄격", "심각", "위험", "치명", "유용", "편리", "훌륭",
        "탁월", "신속", "원활", "빈번", "활발", "풍부", "유리", "익숙", "친숙", "건강", "신선",
        "깨끗", "조용", "친절", "민감", "취약", "견고", "유연", "뚜렷", "정밀", "미세", "거대",
        "방대", "막대", "철저", "신중", "과도", "타당", "정당", "부당", "상당", "무관", "유관",
        "유한", "무한", "급격", "극심", "현저", "미미", "희박", "순수", "온화", "완만", "당연",
        "필연", "우연", "공정", "평등", "확실", "유력", "긴급", "중대", "평범", "비범", "생생",
        "밀접", "긴밀", "느슨", "단단", "튼튼", "용이", "난해", "진지", "성실", "솔직", "겸손",
        "오만", "교만", "냉정", "침착", "치밀", "영리", "총명", "현명", "미묘", "기묘", "이상",
        "희귀", "진귀", "귀중", "소중", "막중", "다행", "불행", "행복", "유익", "무익", "유해",
        "무해", "무난", "미흡", "비참", "처참", "곤란", "불안", "편안", "유쾌", "불쾌", "대담",
        "용감", "과감", "담대", "능숙", "미숙", "노련", "미안", "죄송", "안타", "다정", "친밀",
        "긴박", "위급", "급박", "간절", "절실", "선명", "희미", "은은", "잔잔", "고요", "적막",
        "막막", "갑갑", "답답", "섭섭", "서운", "무해", "유해", "순진", "완고", "명쾌", "상쾌",
        "불길", "심심", "따뜻", "서늘", "시원", "한산", "번잡", "생소", "불균형",
    ];
    let trimmed = prefix.trim_end();
    if trimmed.is_empty() {
        return false;
    }
    if let Some(stem_with_i) = trimmed.strip_suffix("기도")
        && stem_with_i.ends_with('이')
        && !is_korean_ida_verb_stem_before_gido(stem_with_i)
    {
        return true;
    }
    if HADA_ADJ_MULTI_STEMS
        .iter()
        .any(|stem| trimmed.ends_with(stem))
    {
        return true;
    }
    const HADA_ADJ_SINGLE_WORD_STEMS: &[&str] = &["강", "약", "흔", "귀", "진", "순", "뻔"];
    HADA_ADJ_SINGLE_WORD_STEMS.iter().any(|stem| {
        if let Some(before) = trimmed.strip_suffix(stem) {
            before.is_empty()
                || before
                    .chars()
                    .next_back()
                    .is_none_or(|c| !('\u{AC00}'..='\u{D7A3}').contains(&c))
        } else {
            false
        }
    })
}

fn skip_trailing_inline_citations(after: &str) -> &str {
    let mut rest = after;
    while rest.starts_with('[') && !rest.starts_with("[[") {
        let Some(close_rel) = rest[1..].find(']') else {
            break;
        };
        let inner = &rest[1..1 + close_rel];
        if inner.is_empty() || inner.len() > 40 || inner.contains(['\n', '[']) {
            break;
        }
        rest = &rest[1 + close_rel + 1..];
    }
    rest
}

fn replace_korean_copula_imnida(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("입니다") {
        let prefix = &rest[..pos];
        let after = &rest[pos + "입니다".len()..];
        let after_citations = skip_trailing_inline_citations(after);
        let is_sentence_boundary = after_citations.is_empty()
            || after_citations.starts_with([
                '.', '!', '?', '…', ';', ':', ',', ')', '(', '”', '’', '"', '\'', ' ', '\n',
            ]);
        let trimmed_prefix = prefix.trim_end_matches([
            '’', '”', '"', '\'', ')', '』', '」', '》', '】', '〉', '»', '`', '*', '_', '~',
        ]);
        let mut prev_char = trimmed_prefix.chars().last();
        if prev_char == Some(']')
            && let Some(inner_start) = trimmed_prefix.rfind('|')
        {
            let inner = trimmed_prefix[inner_start + 1..].trim_end_matches(']');
            prev_char = inner
                .trim_end_matches([
                    '’', '”', '"', '\'', ')', '』', '」', '》', '】', '〉', '»', '`', '*', '_', '~',
                ])
                .chars()
                .last();
        }
        result.push_str(prefix);
        if is_sentence_boundary {
            if let Some(ch) = prev_char
                && (0xAC00..=0xD7A3).contains(&(ch as u32))
            {
                let stem_before = trimmed_prefix.strip_suffix(ch).unwrap_or("");
                let is_passive_ida_verb = (ch == '쓰'
                    && stem_before
                        .chars()
                        .next_back()
                        .is_none_or(|p| !('\u{AC00}'..='\u{D7A3}').contains(&p)))
                    || (matches!(ch, '보' | '모' | '트' | '짜' | '끼')
                        && (stem_before
                            .chars()
                            .next_back()
                            .is_none_or(|p| !('\u{AC00}'..='\u{D7A3}').contains(&p))
                            || (ch == '보' && stem_before.ends_with(['돋', '선', '내', '엿']))));
                if ch == '아' && trimmed_prefix.ends_with("아") {
                    result.push_str("입니다");
                } else if is_passive_ida_verb {
                    result.push_str("인다");
                } else if has_korean_final_consonant(ch) {
                    result.push_str("이다");
                } else {
                    result.push('다');
                }
            } else if trimmed_prefix.ends_with("]]") {
                result.push_str("이다");
            } else if let Some(ch) = prev_char
                && ch.is_ascii_alphanumeric()
            {
                if matches!(ch, '2' | '4' | '5' | '9') {
                    result.push('다');
                } else {
                    result.push_str("이다");
                }
            } else {
                result.push_str("입니다");
            }
        } else {
            result.push_str("입니다");
        }
        rest = after;
    }
    result.push_str(rest);
    result
}

pub fn normalize_korean_narration_endings(out: &mut String) {
    let is_boundary = |after: &str| {
        let tail = skip_trailing_inline_citations(after);
        tail.is_empty()
            || tail.starts_with([
                '.', '!', '?', '…', ';', ':', ',', ')', '(', '”', '’', '"', '\'', ' ', '\n',
            ])
    };

    // 1. Explicit irregular/adjective formal -> plain endings
    for (formal, plain) in [
        ("있지 않습니다", "있지 않다"),
        ("그렇지 않습니다", "그렇지 않다"),
        ("많지 않습니다", "많지 않다"),
        ("좋지 않습니다", "좋지 않다"),
        ("높지 않습니다", "높지 않다"),
        ("크지 않습니다", "크지 않다"),
        ("작지 않습니다", "작지 않다"),
        ("곳이죠", "곳이다"),
        ("뿐이죠", "뿐이다"),
        ("거죠", "거다"),
        ("거예요", "거다"),
        ("싶습니다", "싶다"),
        ("아닙니다", "아니다"),
        ("힘듭니다", "힘들다"),
        ("올바릅니다", "올바르다"),
        ("남다릅니다", "남다르다"),
        ("다릅니다", "다르다"),
        ("빠릅니다", "빠르다"),
        ("푸릅니다", "푸르다"),
        ("게으릅니다", "게으르다"),
        ("고릅니다", "고르다"),
        ("큽니다", "크다"),
        ("나쁩니다", "나쁘다"),
        ("바쁩니다", "바쁘다"),
        ("기쁩니다", "기쁘다"),
        ("슬픕니다", "슬프다"),
        ("아픕니다", "아프다"),
        ("예쁩니다", "예쁘다"),
        ("고픕니다", "고프다"),
        ("비쌉니다", "비싸다"),
        ("값쌉니다", "값싸다"),
        ("짭니다", "짜다"),
        ("깁니다", "길다"),
        ("멉니다", "멀다"),
        ("거칩니다", "거칠다"),
        ("드뭅니다", "드물다"),
        ("가늡니다", "가늘다"),
        ("둥굽니다", "둥글다"),
        ("서툽니다", "서툴다"),
        ("있습니다", "있다"),
        ("없습니다", "없다"),
        ("같습니다", "같다"),
        ("많습니다", "많다"),
        ("적습니다", "적다"),
        ("작습니다", "작다"),
        ("높습니다", "높다"),
        ("낮습니다", "낮다"),
        ("좋습니다", "좋다"),
        ("나쁩니다", "나쁘다"),
        ("그렇습니다", "그렇다"),
        ("이렇습니다", "이렇다"),
        ("저렇습니다", "저렇다"),
        ("어떻습니다", "어떻다"),
        ("스럽습니다", "스럽다"),
        ("어렵습니다", "어렵다"),
        ("쉽습니다", "쉽다"),
        ("새롭습니다", "새롭다"),
        ("자유롭습니다", "자유롭다"),
        ("이롭습니다", "이롭다"),
        ("해롭습니다", "해롭다"),
        ("흥미롭습니다", "흥미롭다"),
        ("신비롭습니다", "신비롭다"),
        ("슬기롭습니다", "슬기롭다"),
        ("평화롭습니다", "평화롭다"),
        ("풍요롭습니다", "풍요롭다"),
        ("경이롭습니다", "경이롭다"),
        ("외롭습니다", "외롭다"),
        ("괴롭습니다", "괴롭다"),
        ("아름답습니다", "아름답다"),
        ("가깝습니다", "가깝다"),
        ("반갑습니다", "반갑다"),
        ("무겁습니다", "무겁다"),
        ("가볍습니다", "가볍다"),
        ("두껍습니다", "두껍다"),
        ("얇습니다", "얇다"),
        ("넓습니다", "넓다"),
        ("좁습니다", "좁다"),
        ("짧습니다", "짧다"),
        ("깊습니다", "깊다"),
        ("굵습니다", "굵다"),
        ("밝습니다", "밝다"),
        ("맑습니다", "맑다"),
        ("춥습니다", "춥다"),
        ("덥습니다", "덥다"),
        ("뜨겁습니다", "뜨겁다"),
        ("차갑습니다", "차갑다"),
        ("어둡습니다", "어둡다"),
        ("부드럽습니다", "부드럽다"),
        ("두렵습니다", "두렵다"),
        ("부럽습니다", "부럽다"),
        ("그립습니다", "그립다"),
        ("귀엽습니다", "귀엽다"),
        ("고맙습니다", "고맙다"),
        ("고달픕니다", "고달프다"),
        ("슬픕니다", "슬프다"),
        ("기쁩니다", "기쁘다"),
        ("바쁩니다", "바쁘다"),
        ("아픕니다", "아프다"),
        (" 큽니다", " 크다"),
        ("됩니다", "된다"),
        ("잡습니다", "잡는다"),
        ("찾습니다", "찾는다"),
        ("얻습니다", "얻는다"),
        ("받습니다", "받는다"),
        ("읽습니다", "읽는다"),
        ("남습니다", "남는다"),
        ("먹습니다", "먹는다"),
        ("닫습니다", "닫는다"),
        ("막습니다", "막는다"),
        ("줄어듭니다", "줄어든다"),
        ("늘어납니다", "늘어난다"),
    ] {
        if out.contains(formal) {
            let mut search_from = 0usize;
            while let Some(rel) = out[search_from..].find(formal) {
                let abs = search_from + rel;
                let after = &out[abs + formal.len()..];
                let tail = skip_trailing_inline_citations(after);
                let cited = tail.len() < after.len();
                let boundary_ok = tail.is_empty()
                    || tail.starts_with(['.', '!', '…', ';', ':', ',', ')', '”', '’'])
                    || (!cited
                        && (after.starts_with(" (")
                            || after.starts_with(" —")
                            || after.starts_with(" –")));
                if boundary_ok {
                    out.replace_range(abs..abs + formal.len(), plain);
                    search_from = abs + plain.len();
                } else {
                    search_from = abs + formal.len();
                }
            }
        }
    }

    // 2. Context-aware `~하지 않습니다` -> `~하지 않다` (adj) vs `~하지 않는다` (verb)
    if out.contains("하지 않습니다") {
        let mut fixed = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(pos) = rest.find("하지 않습니다") {
            let prefix = &rest[..pos];
            let after = &rest[pos + "하지 않습니다".len()..];
            fixed.push_str(prefix);
            if is_boundary(after) {
                if is_korean_hada_adjective_stem(prefix) {
                    fixed.push_str("하지 않다");
                } else {
                    fixed.push_str("하지 않는다");
                }
            } else {
                fixed.push_str("하지 않습니다");
            }
            rest = after;
        }
        fixed.push_str(rest);
        *out = fixed;
    }

    // 3. Remaining `~지 않습니다` (되지 않습니다 등)
    if out.contains("지 않습니다") {
        let mut fixed = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(pos) = rest.find("지 않습니다") {
            let prefix = &rest[..pos];
            let after = &rest[pos + "지 않습니다".len()..];
            fixed.push_str(prefix);
            if is_boundary(after) {
                fixed.push_str("지 않는다");
            } else {
                fixed.push_str("지 않습니다");
            }
            rest = after;
        }
        fixed.push_str(rest);
        *out = fixed;
    }

    // 4. Context-aware `<stem>합니다` -> `<stem>하다` (adjective) vs `<stem>한다` (verb)
    if out.contains("합니다") {
        let mut fixed = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(pos) = rest.find("합니다") {
            let prefix = &rest[..pos];
            let after = &rest[pos + "합니다".len()..];
            fixed.push_str(prefix);
            if is_boundary(after) {
                if is_korean_hada_adjective_stem(prefix) {
                    fixed.push_str("하다");
                } else {
                    fixed.push_str("한다");
                }
            } else {
                fixed.push_str("합니다");
            }
            rest = after;
        }
        fixed.push_str(rest);
        *out = fixed;
    }

    // 5. General Unicode Hangul past/future `ㅆ` batchim + `습니다` -> `<syllable>다`
    if out.contains("습니다") {
        let mut fixed = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(pos) = rest.find("습니다") {
            let prefix = &rest[..pos];
            let after = &rest[pos + "습니다".len()..];
            fixed.push_str(prefix);
            if is_boundary(after) && prefix.chars().last().is_some_and(has_korean_ss_batchim) {
                fixed.push('다');
            } else {
                fixed.push_str("습니다");
            }
            rest = after;
        }
        fixed.push_str(rest);
        *out = fixed;
    }

    // 6. General copula `<noun>입니다` -> `<noun>이다` / `<noun>다`
    if out.contains("입니다") {
        *out = replace_korean_copula_imnida(out);
    }

    // 7. General Unicode Hangul `<syllable with ㅂ batchim>니다` -> `<syllable with ㄴ batchim>다`
    //    (covers 씁니다->쓴다, 봅니다->본다, 만듭니다->만든다, 보여줍니다->보여준다, 열립니다->열린다, etc.)
    if out.contains("니다") {
        let mut fixed = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(pos) = rest.find("니다") {
            let prefix = &rest[..pos];
            let after = &rest[pos + "니다".len()..];
            if is_boundary(after)
                && let Some(last_ch) = prefix.chars().last()
            {
                let code = last_ch as u32;
                let ip_has_hangul_stem = last_ch != '입'
                    || prefix[..prefix.len() - last_ch.len_utf8()]
                        .chars()
                        .last()
                        .is_some_and(|p| ('\u{AC00}'..='\u{D7A3}').contains(&p));
                if last_ch != '습'
                    && ip_has_hangul_stem
                    && (0xAC00..=0xD7A3).contains(&code)
                    && (code - 0xAC00) % 28 == 17
                {
                    let prefix_without_last = &prefix[..prefix.len() - last_ch.len_utf8()];
                    let replaced_syllable = char::from_u32(code - 17 + 4).unwrap_or(last_ch);
                    fixed.push_str(prefix_without_last);
                    fixed.push(replaced_syllable);
                    fixed.push('다');
                    rest = after;
                    continue;
                }
            }
            fixed.push_str(prefix);
            fixed.push_str("니다");
            rest = after;
        }
        fixed.push_str(rest);
        *out = fixed;
    }

    // 8. Fix common Korean adjective `-ㄴ다` conjugation errors (`필요한다` -> `필요하다`)
    for (bad_adj, good_adj) in [
        ("필요한다", "필요하다"),
        ("중요한다", "중요하다"),
        ("불가능한다", "불가능하다"),
        ("가능한다", "가능하다"),
        ("유명한다", "유명하다"),
        ("다양한다", "다양하다"),
        ("동일한다", "동일하다"),
        ("유사한다", "유사하다"),
        ("적합한다", "적합하다"),
        ("간단한다", "간단하다"),
        ("복잡한다", "복잡하다"),
        ("정확한다", "정확하다"),
        ("안전한다", "안전하다"),
        ("완벽한다", "완벽하다"),
        ("충분한다", "충분하다"),
        ("부족한다", "부족하다"),
        ("투명한다", "투명하다"),
        ("특별한다", "특별하다"),
        ("유용한다", "유용하다"),
        ("불균형한다", "불균형하다"),
        ("불완전한다", "불완전하다"),
        ("부적절한다", "부적절하다"),
        ("필요하지 않는다", "필요하지 않다"),
        ("가능하지 않는다", "가능하지 않다"),
        ("충분하지 않는다", "충분하지 않다"),
    ] {
        if out.contains(bad_adj) {
            *out = out.replace(bad_adj, good_adj);
        }
    }

    // 8b. Copula `<noun>이기도 한다` -> `<noun>이기도 하다` (excluding true `-이-` verb stems)
    if out.contains("이기도 한다") {
        let mut fixed = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(pos) = rest.find("이기도 한다") {
            let prefix = &rest[..pos];
            let after = &rest[pos + "이기도 한다".len()..];
            fixed.push_str(prefix);
            let stem_with_i = format!("{prefix}이");
            if is_boundary(after) && !is_korean_ida_verb_stem_before_gido(&stem_with_i) {
                fixed.push_str("이기도 하다");
            } else {
                fixed.push_str("이기도 한다");
            }
            rest = after;
        }
        fixed.push_str(rest);
        *out = fixed;
    }

    // 8c. Fix unambiguous dictionary-lemma verb endings emitted in narration (`받아들이다.`, `[을/를] 줄이다.`).
    for verb_dict in ["받아들이다", "줄이다", "높이다"] {
        if out.contains(verb_dict) {
            let mut fixed = String::with_capacity(out.len());
            let mut rest = out.as_str();
            let repl = match verb_dict {
                "받아들이다" => "받아들인다",
                "줄이다" => "줄인다",
                _ => "높인다",
            };
            while let Some(pos) = rest.find(verb_dict) {
                let prefix = &rest[..pos];
                let after = &rest[pos + verb_dict.len()..];
                let clause_start = prefix
                    .rfind(['.', '!', '?', '\n', ';', '“', '‘'])
                    .map(|idx| idx + prefix[idx..].chars().next().map_or(1, char::len_utf8))
                    .unwrap_or(0);
                let clause_prefix = &prefix[clause_start..];
                let ok_verb = if verb_dict == "받아들이다" {
                    true
                } else {
                    (clause_prefix.contains("을 ") || clause_prefix.contains("를 "))
                        && !clause_prefix.trim_end().ends_with("의")
                        && !(verb_dict == "줄이다"
                            && ["한", "두", "세", "네", "몇", "여러", "각", "마지막", "첫"]
                                .iter()
                                .any(|q| clause_prefix.trim_end().ends_with(q)))
                };
                fixed.push_str(prefix);
                if ok_verb
                    && is_boundary(after)
                    && prefix
                        .chars()
                        .last()
                        .is_none_or(|c| !('\u{AC00}'..='\u{D7A3}').contains(&c))
                {
                    fixed.push_str(repl);
                } else {
                    fixed.push_str(verb_dict);
                }
                rest = after;
            }
            fixed.push_str(rest);
            *out = fixed;
        }
    }

    // 9. Quote-aware sentence-ending polite `~해요 / ~어요 / ~아요 / ~이야` normalization in non-dialogue prose
    let normalize_step9_chunk = |chunk: &str| -> String {
        let mut s = chunk.to_string();
        if s.contains("해요.") {
            let mut fixed = String::with_capacity(s.len());
            let mut rest = s.as_str();
            while let Some(pos) = rest.find("해요.") {
                let prefix = &rest[..pos];
                let after = &rest[pos + "해요.".len()..];
                fixed.push_str(prefix);
                if is_korean_hada_adjective_stem(prefix) {
                    fixed.push_str("하다.");
                } else {
                    fixed.push_str("한다.");
                }
                rest = after;
            }
            fixed.push_str(rest);
            s = fixed;
        }
        if s.contains("하지 않아요") {
            let mut fixed = String::with_capacity(s.len());
            let mut rest = s.as_str();
            while let Some(pos) = rest.find("하지 않아요") {
                let prefix = &rest[..pos];
                let after = &rest[pos + "하지 않아요".len()..];
                fixed.push_str(prefix);
                if after.starts_with(['.', '!', '…', '\n', ')']) {
                    if is_korean_hada_adjective_stem(prefix) {
                        fixed.push_str("하지 않다");
                    } else {
                        fixed.push_str("하지 않는다");
                    }
                } else {
                    fixed.push_str("하지 않아요");
                }
                rest = after;
            }
            fixed.push_str(rest);
            s = fixed;
        }
        for (non_plain, plain) in [
            ("아니에요.", "아니다."),
            ("싶어요.", "싶다."),
            ("했어요.", "했다."),
            ("됐어요.", "됐다."),
            ("왔어요.", "왔다."),
            ("갔어요.", "갔다."),
            ("났어요.", "났다."),
            ("졌어요.", "졌다."),
            ("렸어요.", "렸다."),
            ("있어요.", "있다."),
            ("없어요.", "없다."),
            ("같아요.", "같다."),
            ("많아요.", "많다."),
            ("적어요.", "적다."),
            ("좋아요.", "좋다."),
            ("작아요.", "작다."),
            ("높아요.", "높다."),
            ("낮아요.", "낮다."),
            ("넓어요.", "넓다."),
            ("좁아요.", "좁다."),
            ("길어요.", "길다."),
            ("짧아요.", "짧다."),
            ("돼요.", "된다."),
            ("봐요.", "본다."),
            ("와요.", "온다."),
            ("가요.", "간다."),
            ("네요.", "다."),
            ("군요.", "다."),
            ("것이죠.", "것이다."),
            ("거죠.", "거다."),
            ("이죠.", "이다."),
            ("있죠.", "있다."),
            ("없죠.", "없다."),
            ("같죠.", "같다."),
            ("맞죠.", "맞다."),
            ("하죠.", "한다."),
            ("되죠.", "된다."),
            ("이야.", "이다."),
            ("거야.", "거다."),
            ("처럼요.", "처럼 말이다."),
        ] {
            if s.contains(non_plain) {
                s = s.replace(non_plain, plain);
            }
        }
        // Generic `<ㅆ-batchim Hangul>어요` / `<ㅆ-batchim Hangul>죠` -> `<syllable>다` at sentence end
        for suffix in ["어요", "죠"] {
            if s.contains(suffix) {
                let mut fixed = String::with_capacity(s.len());
                let mut rest = s.as_str();
                while let Some(pos) = rest.find(suffix) {
                    let prefix = &rest[..pos];
                    let after = &rest[pos + suffix.len()..];
                    fixed.push_str(prefix);
                    if after.starts_with(['.', '!', '…', '\n', ')'])
                        && prefix.chars().last().is_some_and(has_korean_ss_batchim)
                    {
                        fixed.push('다');
                    } else {
                        fixed.push_str(suffix);
                    }
                    rest = after;
                }
                fixed.push_str(rest);
                s = fixed;
            }
        }
        // Generic copula `<cons>이에요.` -> `<cons>이다.` and `<vowel>예요.` -> `<vowel>다.`
        if s.contains("이에요") {
            let mut fixed = String::with_capacity(s.len());
            let mut rest = s.as_str();
            while let Some(pos) = rest.find("이에요") {
                let prefix = &rest[..pos];
                let after = &rest[pos + "이에요".len()..];
                fixed.push_str(prefix);
                let has_cons = prefix.chars().last().is_some_and(|c| {
                    let code = c as u32;
                    (0xAC00..=0xD7A3).contains(&code) && (code - 0xAC00) % 28 != 0
                });
                if has_cons && after.starts_with(['.', '!', '…', '\n', ')']) {
                    fixed.push_str("이다");
                } else {
                    fixed.push_str("이에요");
                }
                rest = after;
            }
            fixed.push_str(rest);
            s = fixed;
        }
        if s.contains("예요") {
            let mut fixed = String::with_capacity(s.len());
            let mut rest = s.as_str();
            while let Some(pos) = rest.find("예요") {
                let prefix = &rest[..pos];
                let after = &rest[pos + "예요".len()..];
                fixed.push_str(prefix);
                let has_vowel = prefix.chars().last().is_some_and(|c| {
                    let code = c as u32;
                    (0xAC00..=0xD7A3).contains(&code) && (code - 0xAC00) % 28 == 0
                });
                if has_vowel && after.starts_with(['.', '!', '…', '\n', ')']) {
                    fixed.push('다');
                } else {
                    fixed.push_str("예요");
                }
                rest = after;
            }
            fixed.push_str(rest);
            s = fixed;
        }
        s
    };

    let mut rebuilt = String::with_capacity(out.len());
    let mut seg_buf = String::new();
    let mut dq_depth = 0usize;
    let mut sq_depth = 0usize;
    for ch in out.chars() {
        match ch {
            '“' | '「' => {
                if dq_depth == 0 && sq_depth == 0 && !seg_buf.is_empty() {
                    rebuilt.push_str(&normalize_step9_chunk(&seg_buf));
                    seg_buf.clear();
                }
                dq_depth += 1;
                rebuilt.push(ch);
            }
            '”' | '」' => {
                dq_depth = dq_depth.saturating_sub(1);
                rebuilt.push(ch);
            }
            '‘' | '『' => {
                if dq_depth == 0 && sq_depth == 0 && !seg_buf.is_empty() {
                    rebuilt.push_str(&normalize_step9_chunk(&seg_buf));
                    seg_buf.clear();
                }
                sq_depth += 1;
                rebuilt.push(ch);
            }
            '’' | '』' => {
                sq_depth = sq_depth.saturating_sub(1);
                rebuilt.push(ch);
            }
            _ if dq_depth == 0 && sq_depth == 0 => seg_buf.push(ch),
            _ => rebuilt.push(ch),
        }
    }
    if !seg_buf.is_empty() {
        rebuilt.push_str(&normalize_step9_chunk(&seg_buf));
    }
    *out = rebuilt;
}

fn is_literal_code_marker_inner(inner: &str) -> bool {
    let t = inner.trim();
    if t.is_empty() || t.contains(char::is_whitespace) {
        return false;
    }
    if !t
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '\\'))
    {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    t.contains('_')
        || t.contains("::")
        || t.starts_with("CVE-")
        || (t.starts_with('-') && t.chars().nth(1).is_some_and(|c| c.is_ascii_alphanumeric()))
        || [
            ".exe", ".dll", ".cfg", ".rs", ".ts", ".tsx", ".js", ".jsx", ".py", ".go", ".cpp",
            ".cc", ".c", ".h", ".hpp", ".json", ".toml", ".yaml", ".yml", ".md", ".sh", ".sql",
            ".css", ".html", ".swift", ".kt", ".java", ".wasm", ".gguf", ".txt",
        ]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

pub fn repair_inline_markers(source_text: &str, out: &mut String) {
    if !source_text.contains("[[") || !source_text.contains("]]") {
        return;
    }
    // 1. Collect expected marker IDs and literal code tokens from source_text (`[[0|...]]`, `[[1|...]]`, `[[img0]]`)
    let mut expected_ids = Vec::new();
    let mut literal_codes: Vec<(usize, String)> = Vec::new();
    let mut scan = source_text;
    while let Some(start) = scan.find("[[") {
        let rest = &scan[start + 2..];
        if let Some(end) = find_matching_double_bracket_close(rest) {
            let inner = &rest[..end];
            if let Some((id_str, body)) = inner.split_once('|') {
                if let Ok(id) = id_str.trim().parse::<usize>() {
                    expected_ids.push(id);
                    if is_literal_code_marker_inner(body) {
                        literal_codes.push((id, body.trim().to_string()));
                    }
                }
            }
            scan = &rest[end + 2..];
        } else {
            break;
        }
    }
    if expected_ids.is_empty() {
        return;
    }

    // 2. Repair malformed single-bracket closers (`[[1|...]`, `[[5|...]()]`) and triple-bracket footnotes (`[[0|[4]]]` -> `[[0|[4]]`)
    for &id in &expected_ids {
        let prefix = format!("[[{id}|");
        let is_footnote_src =
            source_text.contains(&format!("[[{id}|[")) && source_text.contains("]]]");
        let mut search_from = 0usize;
        while let Some(rel_pos) = out[search_from..].find(&prefix) {
            let abs_start = search_from + rel_pos;
            let content_start = abs_start + prefix.len();
            let tail = &out[content_start..];
            // Check if there is a `]]` before any next `[[` or `]`
            let next_open = tail.find("[[").unwrap_or(tail.len());
            let slice = &tail[..next_open];
            if is_footnote_src
                && slice.starts_with('[')
                && !slice.contains("]]]")
                && let Some(d_close) = slice.find("]]")
            {
                let close_abs = content_start + d_close;
                out.replace_range(close_abs..close_abs + 2, "]]]");
                search_from = close_abs + 3;
                continue;
            }
            if let Some(d_close) = slice.find("]]") {
                search_from = content_start + d_close + 2;
                continue;
            }
            if let Some(s_close) = slice.find(']') {
                let inner_end = content_start + s_close;
                // Handle `]()]` artifact or plain single `]`
                if out[inner_end..].starts_with("]()]") {
                    out.replace_range(inner_end..inner_end + 4, "]]");
                } else {
                    out.replace_range(inner_end..inner_end + 1, "]]");
                }
                search_from = inner_end + 2;
            } else if let Some((rel_pos, cjk_ch)) = slice.char_indices().find(|&(_, ch)| {
                (ch == '》' && !slice.contains('《')) || (ch == '】' && !slice.contains('【'))
            }) {
                let inner_end = content_start + rel_pos;
                out.replace_range(inner_end..inner_end + cjk_ch.len_utf8(), "]]");
                search_from = inner_end + 2;
            } else {
                break;
            }
        }
    }

    // 3. Remove accidental duplicate `[[id|...]]` occurrences when source only had 1
    for &id in &expected_ids {
        if expected_ids.iter().filter(|&&x| x == id).count() != 1 {
            continue;
        }
        let prefix = format!("[[{id}|");
        let first = out.find(&prefix);
        let last = out.rfind(&prefix);
        if let (Some(f), Some(l)) = (first, last)
            && f != l
        {
            // Keep the last (or well-placed) marker and unwrap the extra earlier `[[id|...]]` -> `...`
            if let Some(rel_end) = out[f + prefix.len()..].find("]]") {
                let close_start = f + prefix.len() + rel_end;
                out.replace_range(close_start..close_start + 2, "");
                out.replace_range(f..f + prefix.len(), "");
            }
        }
    }

    // 4. Clean stray unbalanced `]`, `】`, `》`, or `(` right next to markers or numbers
    if !source_text.contains('(') && out.contains("]](") {
        *out = out.replace("]](", "]]");
    }
    if !source_text.contains('】') && out.contains("]]】") {
        *out = out.replace("]]】", "]]");
    }
    if !source_text.contains('》') && out.contains("]]》") {
        *out = out.replace("]]》", "]]");
    }
    // Unwrap malformed `[[text]]` without `|` (not `[[imgN]]`), e.g. `[[rustup]]` -> `rustup`
    if out.contains("[[") {
        let mut fixed = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(open) = rest.find("[[") {
            fixed.push_str(&rest[..open]);
            let after_open = &rest[open + 2..];
            // Find the matching `]]` without mistaking `[4]]]`'s inner `[4]` close for the outer `]]`
            if let Some(close) = find_matching_double_bracket_close(after_open) {
                let inner = &after_open[..close];
                if inner.contains('|') || inner.starts_with("img") {
                    fixed.push_str("[[");
                    fixed.push_str(inner);
                    fixed.push_str("]]");
                } else {
                    fixed.push_str(inner);
                }
                rest = &after_open[close + 2..];
            } else {
                fixed.push_str(&rest[open..]);
                rest = "";
                break;
            }
        }
        fixed.push_str(rest);
        *out = fixed;
    }
    if out.contains(']') {
        let mut cleaned = String::with_capacity(out.len());
        let chars: Vec<char> = out.chars().collect();
        let mut i = 0usize;
        let mut in_marker = false;
        let mut inner_brackets = 0usize;
        let mut outer_brackets = 0usize;
        while i < chars.len() {
            if !in_marker && i + 1 < chars.len() && chars[i] == '[' && chars[i + 1] == '[' {
                in_marker = true;
                inner_brackets = 0;
                cleaned.push('[');
                cleaned.push('[');
                i += 2;
                continue;
            }
            if in_marker {
                if chars[i] == '[' {
                    inner_brackets += 1;
                    cleaned.push('[');
                    i += 1;
                    continue;
                }
                if chars[i] == ']' {
                    if inner_brackets > 0 {
                        inner_brackets -= 1;
                        cleaned.push(']');
                        i += 1;
                        continue;
                    }
                    if i + 1 < chars.len() && chars[i + 1] == ']' {
                        in_marker = false;
                        cleaned.push(']');
                        cleaned.push(']');
                        i += 2;
                        continue;
                    }
                }
                cleaned.push(chars[i]);
                i += 1;
                continue;
            }
            if chars[i] == '[' {
                outer_brackets += 1;
                cleaned.push('[');
                i += 1;
                continue;
            }
            if chars[i] == ']' {
                if outer_brackets > 0 {
                    outer_brackets -= 1;
                    cleaned.push(']');
                }
                i += 1;
                continue;
            }
            cleaned.push(chars[i]);
            i += 1;
        }
        *out = cleaned;
    }

    // 5. Restore verbatim literal code/map/CLI identifiers inside unique [[id|...]] markers
    for (id, expected_inner) in &literal_codes {
        if expected_ids.iter().filter(|&&x| x == *id).count() != 1 {
            continue;
        }
        let prefix = format!("[[{id}|");
        let first = out.find(&prefix);
        let last = out.rfind(&prefix);
        if let (Some(pos), Some(last_pos)) = (first, last)
            && pos == last_pos
        {
            let content_start = pos + prefix.len();
            if let Some(rel_end) = find_matching_double_bracket_close(&out[content_start..])
                && &out[content_start..content_start + rel_end] != expected_inner
            {
                out.replace_range(content_start..content_start + rel_end, expected_inner);
            }
        }
    }
}

pub fn enforce_casual_korean_dialogue(out: &mut String) {
    // 1. First-person humble pronouns -> casual pronouns
    for (humble, casual) in [
        ("제가 ", "내가 "),
        ("저도 ", "나도 "),
        ("저는 ", "나는 "),
        ("저한테", "나한테"),
        ("저에게", "나에게"),
        ("제게 ", "내게 "),
        ("저희", "우리"),
    ] {
        if out.contains(humble) {
            *out = out.replace(humble, casual);
        }
    }

    // 2. High-precision conversational phrase & sentence-ending replacements
    for (polite_pat, casual_rep) in [
        ("전해주세요", "전해 줘"),
        ("전달해 주세요", "전해 줘"),
        ("말해주세요", "말해 줘"),
        ("말해 주세요", "말해 줘"),
        ("알려주세요", "알려 줘"),
        ("알려 주세요", "알려 줘"),
        ("해 주세요", "해 줘"),
        ("해주세요", "해 줘"),
        ("주세요", "줘"),
        ("대접할게요", "대접할게"),
        ("사줄게요", "사줄게"),
        ("할게요", "할게"),
        ("갈게요", "갈게"),
        ("볼게요", "볼게"),
        ("먹자요?", "먹을래?"),
        ("하고 있군요", "하고 있네"),
        ("하고 있네요", "하고 있네"),
        ("혼자네요?", "혼자구나."),
        ("혼자네요", "혼자구나"),
        ("혼자인군요", "혼자구나"),
        ("그런 거군요", "그런 거구나"),
        ("있군요", "있구나"),
        ("유용하네요", "고맙지"),
        ("다행이네요", "고맙지"),
        ("도움이 되네요", "도움이 돼"),
        ("살겠네요", "살겠어"),
        ("좋지 않아요", "좋지 않아"),
        ("다르지 않아요", "다르지 않아"),
        ("변하지 않아요", "변하지 않아"),
        ("않아요", "않아"),
        ("꽤 다르죠", "꽤 다르지"),
        ("물어보고 싶은 게 있어요", "물어보고 싶은 게 있어"),
        ("알고 있었던 것 같아요", "알고 있었던 것 같던데"),
        ("아는 것 같았어요", "아는 것 같던데"),
        ("같은데요", "같은데"),
        ("같네요", "같아"),
        ("같아요", "같아"),
        ("않았나요?", "않았어?"),
        ("아, 그렇군요", "아, 그렇지"),
        ("그렇군요", "그렇군"),
        ("그러네요", "그렇네"),
        ("건가요?", "거야?"),
        ("건가요", "거야"),
        ("인가요?", "이야?"),
        ("인가요", "인가"),
        ("일까요?", "일까?"),
        ("할까요?", "할까?"),
        ("될까요?", "될까?"),
        ("볼까요?", "볼까?"),
        ("갈까요?", "갈까?"),
        ("까요?", "까?"),
        ("거예요?", "거야?"),
        ("거예요", "거야"),
        ("이에요?", "이야?"),
        ("이에요", "이야"),
        ("예요?", "야?"),
        ("예요", "야"),
        ("거든요", "거든"),
        ("잖아요", "잖아"),
        ("텐데요", "텐데"),
        ("걸요", "걸"),
        ("래요", "래"),
        ("대요", "대"),
        ("네요", "네"),
        ("군요", "군"),
        ("지요?", "지?"),
        ("지요", "지"),
        ("죠?", "지?"),
        ("죠", "지"),
        ("나요?", "나?"),
        ("나요", "나"),
        ("가요?", "가?"),
        ("가요", "가"),
        ("아닙니다", "아니야"),
        ("입니다", "이야"),
        ("습니다", "다"),
    ] {
        if out.contains(polite_pat) {
            *out = out.replace(polite_pat, casual_rep);
        }
    }

    // 3. General Korean morphological rule for remaining `해체 + 요` (`~아요/~어요/~해요/~워요/~봐요/~와요/~돼요/~줘요/~서요/~써요/~라요/~마요/~자요`)
    //    at sentence boundaries (`.`, `?`, `!`, `…`, `”`, `’`, `"`, `'`).
    const HAECHE_VOWELS: &[char] = &[
        '아', '어', '여', '해', '워', '봐', '와', '돼', '춰', '줘', '둬', '서', '써', '떠', '커',
        '라', '마', '자', '네', '군', '지', '게', '데', '걸',
    ];
    for &v in HAECHE_VOWELS {
        for punct in [".", "?", "!", "…", "”", "’", "\"", "'"] {
            let pat = format!("{v}요{punct}");
            if out.contains(&pat) {
                let rep = format!("{v}{punct}");
                *out = out.replace(&pat, &rep);
            }
        }
        let end_pat = format!("{v}요");
        if out.ends_with(&end_pat) {
            out.pop(); // strip trailing '요'
        }
    }
}

pub fn strip_spurious_question_mark(source_text: &str, out: &mut String) {
    if source_text.contains('？') || source_text.contains('?') {
        return;
    }
    let trimmed = source_text.trim();
    // Do not strip `?` if Japanese source clearly ends with an interrogative particle without `？`
    for q_suffix in ["のか」", "かい」", "かね」", "の」", "かな」", "か」"] {
        if trimmed.ends_with(q_suffix) {
            return;
        }
    }
    if out.contains("필요 없을까?") {
        *out = out.replace("필요 없을까?", "필요 없겠지.");
    }
    if out.ends_with("?”") {
        let new_len = out.len() - "?”".len();
        out.truncate(new_len);
        out.push_str(".”");
    } else if out.ends_with("?’") {
        let new_len = out.len() - "?’".len();
        out.truncate(new_len);
        out.push_str(".’");
    } else if out.ends_with('?') {
        out.pop();
        out.push('.');
    }
    for (spurious_q, declarative_rep) in [
        ("혼자야.”", "혼자구나.”"),
        ("혼자야?”", "혼자구나.”"),
        ("그런 거야.’", "그런 거구나.’"),
        ("그런 거야?’", "그런 거구나.’"),
    ] {
        if out.contains(spurious_q) {
            *out = out.replace(spurious_q, declarative_rep);
        }
    }
}

#[allow(dead_code)]
pub fn postprocess_novel_output(source_text: &str, style: &str, out: String) -> String {
    postprocess_translation_output(source_text, "한국어", style, out)
}

fn fix_english_billion_to_korean(source_text: &str, out: &mut String) {
    let lower = source_text.to_ascii_lowercase();
    if !lower.contains("billion") || !out.contains('억') {
        return;
    }
    let mut scan = lower.as_str();
    while let Some(pos) = scan.find("billion") {
        let before = scan[..pos].trim_end();
        let num_start = before
            .rfind(|c: char| !(c.is_ascii_digit() || c == '.'))
            .map(|i| i + 1)
            .unwrap_or(0);
        let num_str = before[num_start..].trim();
        if !num_str.is_empty()
            && num_str.chars().any(|c| c.is_ascii_digit())
            && let Ok(val) = num_str.parse::<f64>()
        {
            let eok_val = val * 10.0;
            let formatted_eok = if (eok_val - eok_val.round()).abs() < 1e-6 {
                format!("{}", eok_val.round() as i64)
            } else {
                let s = format!("{eok_val:.2}");
                s.trim_end_matches('0').trim_end_matches('.').to_string()
            };
            let wrong_with_space = format!("{num_str} 억");
            let wrong_tight = format!("{num_str}억");
            let right_tight = format!("{formatted_eok}억");
            if out.contains(&wrong_with_space) {
                *out = out.replace(&wrong_with_space, &right_tight);
            }
            if out.contains(&wrong_tight) {
                *out = out.replace(&wrong_tight, &right_tight);
            }
        }
        scan = &scan[pos + "billion".len()..];
    }
}

fn fix_korean_code_token_particles(out: &mut String) {
    const VOWEL_SUFFIXES: &[&str] = &[
        ".cpp", ".rs", ".py", ".js", ".ts", ".jsx", ".tsx", ".go", ".md", ".sh", ".css", ".txt",
        ".java", ".swift", ".kt", ".exe", ".wasm", "er]]", "or]]", "ash", "esh", "ish", "osh",
        "ush",
    ];
    for suffix in VOWEL_SUFFIXES {
        for (bad_p, good_p) in [("은", "는"), ("이", "가"), ("을", "를"), ("과", "와")] {
            let pat = format!("{suffix}{bad_p}");
            let mut search_from = 0usize;
            while let Some(rel) = out[search_from..].find(&pat) {
                let abs = search_from + rel;
                let after = &out[abs + pat.len()..];
                let ok_boundary = after.is_empty()
                    || after.starts_with(|c: char| {
                        c.is_whitespace() || matches!(c, ',' | '.' | '!' | '?' | ';' | ':')
                    });
                if ok_boundary {
                    let p_start = abs + suffix.len();
                    out.replace_range(p_start..abs + pat.len(), good_p);
                    search_from = p_start + good_p.len();
                } else {
                    search_from = abs + pat.len();
                }
            }
        }
    }
    const VOWEL_ACRONYMS: &[&str] = &[
        "API", "CLI", "UI", "UX", "CPU", "GPU", "URI", "OS", "JS", "TS", "CSS", "HTTPS", "TLS",
        "CORS", "DNS", "SaaS", "K8s",
    ];
    for acr in VOWEL_ACRONYMS {
        for paren_opt in ["", ")"] {
            let suffix = format!("{acr}{paren_opt}");
            for (bad_p, good_p) in [("은", "는"), ("이", "가"), ("을", "를"), ("과", "와")] {
                let pat = format!("{suffix}{bad_p}");
                let mut search_from = 0usize;
                while let Some(rel) = out[search_from..].find(&pat) {
                    let abs = search_from + rel;
                    let allow_lower_prefix = matches!(*acr, "OS" | "JS" | "TS" | "CSS");
                    let before_ok = abs == 0
                        || out[..abs].chars().last().is_some_and(|c| {
                            !c.is_ascii_alphanumeric()
                                || (allow_lower_prefix && c.is_ascii_lowercase())
                        });
                    let after = &out[abs + pat.len()..];
                    let ok_boundary = after.is_empty()
                        || after.starts_with(|c: char| {
                            c.is_whitespace() || matches!(c, ',' | '.' | '!' | '?' | ';' | ':')
                        });
                    if before_ok && ok_boundary {
                        let p_start = abs + suffix.len();
                        out.replace_range(p_start..abs + pat.len(), good_p);
                        search_from = p_start + good_p.len();
                    } else {
                        search_from = abs + pat.len();
                    }
                }
            }
        }
    }
    const BATCHIM_L_ACRONYMS: &[&str] = &[
        "SQL", "HTML", "XML", "YAML", "TOML", "URL", "SSL", "TTL", "ACL", "WSL",
    ];
    for acr in BATCHIM_L_ACRONYMS {
        for paren_opt in ["", ")"] {
            let suffix = format!("{acr}{paren_opt}");
            for (bad_p, good_p) in [("는", "은"), ("가", "이"), ("를", "을"), ("와", "과")] {
                let pat = format!("{suffix}{bad_p}");
                let mut search_from = 0usize;
                while let Some(rel) = out[search_from..].find(&pat) {
                    let abs = search_from + rel;
                    let allow_lower_prefix = *acr == "SQL";
                    let before_ok = abs == 0
                        || out[..abs].chars().last().is_some_and(|c| {
                            !c.is_ascii_alphanumeric()
                                || (allow_lower_prefix && c.is_ascii_lowercase())
                        });
                    let after = &out[abs + pat.len()..];
                    let ok_boundary = after.is_empty()
                        || after.starts_with(|c: char| {
                            c.is_whitespace() || matches!(c, ',' | '.' | '!' | '?' | ';' | ':')
                        });
                    if before_ok && ok_boundary {
                        let p_start = abs + suffix.len();
                        out.replace_range(p_start..abs + pat.len(), good_p);
                        search_from = p_start + good_p.len();
                    } else {
                        search_from = abs + pat.len();
                    }
                }
            }
        }
    }
    // Identifier/version digits attached to ASCII letters/punctuation (e.g. `(AV1)는` -> `(AV1)은`, `DDR5은` -> `DDR5는`).
    for (digit, is_batchim) in [
        ('0', true),
        ('1', true),
        ('3', true),
        ('6', true),
        ('7', true),
        ('8', true),
        ('2', false),
        ('4', false),
        ('5', false),
        ('9', false),
    ] {
        let pairs: &[(&str, &str)] = if is_batchim {
            &[("는", "은"), ("가", "이"), ("를", "을"), ("와", "과")]
        } else {
            &[("은", "는"), ("이", "가"), ("을", "를"), ("과", "와")]
        };
        for paren_opt in ["", ")"] {
            let suffix = format!("{digit}{paren_opt}");
            for (bad_p, good_p) in pairs {
                let pat = format!("{suffix}{bad_p}");
                let mut search_from = 0usize;
                while let Some(rel) = out[search_from..].find(&pat) {
                    let abs = search_from + rel;
                    let prev_is_ident_ascii = out[..abs]
                        .chars()
                        .last()
                        .is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, '-' | '/' | '.'));
                    let after = &out[abs + pat.len()..];
                    let ok_boundary = after.is_empty()
                        || after.starts_with(|c: char| {
                            c.is_whitespace() || matches!(c, ',' | '.' | '!' | '?' | ';' | ':')
                        });
                    if prev_is_ident_ascii && ok_boundary {
                        let p_start = abs + suffix.len();
                        out.replace_range(p_start..abs + pat.len(), good_p);
                        search_from = p_start + good_p.len();
                    } else {
                        search_from = abs + pat.len();
                    }
                }
            }
        }
    }
}

pub fn fix_korean_morphology_pure(out: &mut String) {
    if out.contains("습니다") {
        for (bad_rieul, good_rieul) in [
            ("길습니다", "깁니다"),
            ("멀습니다", "멉니다"),
            ("알습니다", "압니다"),
            ("만들습니다", "만듭니다"),
            ("열습니다", "엽니다"),
            ("살습니다", "삽니다"),
            ("팔습니다", "팝니다"),
            ("울습니다", "웁니다"),
            ("날습니다", "납니다"),
            ("달습니다", "답니다"),
            ("들습니다", "듭니다"),
            ("불습니다", "붑니다"),
            ("거칠습니다", "거칩니다"),
            ("드물습니다", "드뭅니다"),
            ("가늘습니다", "가늡니다"),
            ("둥글습니다", "둥굽니다"),
            ("서툴습니다", "서툽니다"),
        ] {
            for punct in [".", "!", "?", "…", ",", ";", ":", ")", "”", "’", " ", "\n"] {
                let pat = format!("{bad_rieul}{punct}");
                if out.contains(&pat) {
                    let rep = format!("{good_rieul}{punct}");
                    *out = out.replace(&pat, &rep);
                }
            }
            if out.ends_with(bad_rieul) {
                let new_len = out.len() - bad_rieul.len();
                out.truncate(new_len);
                out.push_str(good_rieul);
            }
        }
    }
    if out.contains("씨님") {
        *out = out.replace("씨님", "씨");
    }
    if out.contains("삼할 ") {
        for noun in ["수", "것", "때", "필요", "뿐"] {
            let pat = format!("삼할 {noun}");
            if out.contains(&pat) {
                let rep = format!("삼을 {noun}");
                *out = out.replace(&pat, &rep);
            }
        }
    }
    if out.contains("을 ") {
        const VERB_FOLLOWS: &[&str] = &[
            "활용", "사용", "처리", "저장", "입력", "출력", "제공", "수행", "전달", "유지",
            "생성", "변경", "관리", "보호", "추출", "분석", "개선", "구현",
        ];
        const SKIP_ROOT_LAST: &[char] = &['가', '마', '노', '이', '지', '나', '부', '그', '조'];
        let mut search_from = 0usize;
        while let Some(rel) = out[search_from..].find("을 ") {
            let abs = search_from + rel;
            let before = &out[..abs];
            let after = &out[abs + "을 ".len()..];
            let prev_word_len = before
                .chars()
                .rev()
                .take_while(|c| ('가'..='힣').contains(c))
                .count();
            let last_ch = before.chars().last();
            let vowel_end_ok = prev_word_len >= 2
                && last_ch.is_some_and(|c| {
                    let code = c as u32;
                    (0xAC00..=0xD7A3).contains(&code)
                        && (code - 0xAC00) % 28 == 0
                        && !SKIP_ROOT_LAST.contains(&c)
                });
            let verb_ok = VERB_FOLLOWS.iter().any(|v| after.starts_with(v));
            if vowel_end_ok && verb_ok {
                out.replace_range(abs..abs + "을".len(), "를");
                search_from = abs + "를 ".len();
            } else {
                search_from = abs + "을 ".len();
            }
        }
    }
    if out.contains("쓰다") {
        for (bad_dict, good_pass) in [
            ("라고도 쓰다", "라고도 쓰인다"),
            ("라고 쓰다", "라고 쓰인다"),
            ("로도 쓰다", "로도 쓰인다"),
        ] {
            for punct in [".", "!", "?", "…", "\n"] {
                let pat = format!("{bad_dict}{punct}");
                if out.contains(&pat) {
                    let rep = format!("{good_pass}{punct}");
                    *out = out.replace(&pat, &rep);
                }
            }
            if out.ends_with(bad_dict) {
                let new_len = out.len() - bad_dict.len();
                out.truncate(new_len);
                out.push_str(good_pass);
            }
        }
    }
    if out.contains("스러기") {
        let mut search_from = 0usize;
        while let Some(rel) = out[search_from..].find("스러기") {
            let abs = search_from + rel;
            let before = &out[..abs];
            let after = &out[abs + "스러기".len()..];
            let prev_ok = before
                .chars()
                .last()
                .is_some_and(|c| ('가'..='힣').contains(&c) && c != '부');
            let after_ok = after.is_empty()
                || after.starts_with([
                    ' ', '.', ',', '!', '?', '…', ')', '\n', '까', '때', '는', '도', '만', '가',
                    '라', '다', '에',
                ]);
            if prev_ok && after_ok {
                out.replace_range(abs..abs + "스러기".len(), "스럽기");
                search_from = abs + "스럽기".len();
            } else {
                search_from = abs + "스러기".len();
            }
        }
    }
    if out.contains("으로") {
        let mut search_from = 0usize;
        while let Some(rel) = out[search_from..].find("으로") {
            let abs = search_from + rel;
            let before = &out[..abs];
            let after = &out[abs + "으로".len()..];
            let prev_word_len = before
                .chars()
                .rev()
                .take_while(|c| ('가'..='힣').contains(c))
                .count();
            let last_is_rieul = before.chars().last().is_some_and(|c| {
                let code = c as u32;
                (0xAC00..=0xD7A3).contains(&code) && (code - 0xAC00) % 28 == 8
            });
            let after_ok = after.is_empty()
                || after.starts_with([
                    ' ', '.', ',', '!', '?', '…', ')', '(', '”', '’', '"', '\'', '\n', ';', ':',
                    '서', '써', '만', '도', '는', '의', '부', '까',
                ]);
            if prev_word_len >= 2 && last_is_rieul && after_ok {
                out.replace_range(abs..abs + "으로".len(), "로");
                search_from = abs + "로".len();
            } else {
                search_from = abs + "으로".len();
            }
        }
    }
}

fn dedupe_tautological_korean_apposition(source_text: &str, out: &mut String) {
    const CONNECTORS: &[&str] = &[
        ", 즉 ",
        " 즉, ",
        ", 곧 ",
        ", 또는 ",
        " 또는 ",
        ", 혹은 ",
        " 혹은 ",
    ];
    for _ in 0..4 {
        let mut changed = false;
        'conn_loop: for conn in CONNECTORS {
            let mut search_from = 0usize;
            while let Some(rel) = out[search_from..].find(conn) {
                let conn_pos = search_from + rel;
                let before = &out[..conn_pos];
                let clause_start = before
                    .rfind(['.', '!', '?', '\n', ':', ';', '(', '“', '‘'])
                    .map(|idx| idx + before[idx..].chars().next().map_or(1, char::len_utf8))
                    .unwrap_or(0);
                let clause = before[clause_start..].trim_start();
                let rhs = &out[conn_pos + conn.len()..];

                let mut split_offsets = vec![0usize];
                for (b_idx, ch) in clause.char_indices() {
                    if ch == ' ' && b_idx + 1 < clause.len() {
                        split_offsets.push(b_idx + 1);
                    }
                }
                for offset in split_offsets {
                    let cand_lhs = clause[offset..].trim();
                    let lhs_chars = cand_lhs.chars().count();
                    let hangul_cnt = cand_lhs.chars().filter(|c| ('가'..='힣').contains(c)).count();
                    if (2..=32).contains(&lhs_chars)
                        && hangul_cnt >= 2
                        && !cand_lhs.contains(['"', '“', '”', '‘', '’', '(', ')', '[', ']', ','])
                        && !source_text.contains(cand_lhs)
                        && rhs.starts_with(cand_lhs)
                    {
                        let after_rhs = &rhs[cand_lhs.len()..];
                        let next_ok = after_rhs.chars().next().is_some_and(|c| {
                            matches!(c, '은' | '는' | '이' | '가' | '을' | '를' | '란' | '도' | ',' | ' ')
                        });
                        if next_ok {
                            let lhs_trim_len = cand_lhs.len();
                            let before_trim_end = before.trim_end().len();
                            let replace_start = before_trim_end.saturating_sub(lhs_trim_len);
                            if out.is_char_boundary(replace_start)
                                && before[replace_start..before_trim_end] == *cand_lhs
                            {
                                let replace_end = conn_pos + conn.len() + lhs_trim_len;
                                let replacement = cand_lhs.to_string();
                                out.replace_range(replace_start..replace_end, &replacement);
                                changed = true;
                                break 'conn_loop;
                            }
                        }
                    }
                }
                search_from = conn_pos + conn.len();
            }
        }
        if !changed {
            break;
        }
    }
}

fn normalize_korean_japanese_interpunct(out: &mut String) {
    if !out.contains('・') {
        return;
    }
    let mut rebuilt = Vec::new();
    for line in out.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix('・') {
            let indent = &line[..line.len() - trimmed.len()];
            let body = rest.trim_start();
            if body.is_empty() {
                rebuilt.push(line.replace('・', "·"));
            } else {
                rebuilt.push(format!("{indent}· {}", body.replace('・', "·")));
            }
        } else {
            rebuilt.push(line.replace('・', "·"));
        }
    }
    let trailing_nl = out.ends_with('\n');
    *out = rebuilt.join("\n");
    if trailing_nl {
        out.push('\n');
    }
}

fn fix_korean_inverted_rating_scale(source_text: &str, out: &mut String) {
    if !source_text.to_ascii_lowercase().contains("out of") || !out.contains("점 만점에 ") {
        return;
    }
    let marker = "점 만점에 ";
    let Some(pos) = out.find(marker) else {
        return;
    };
    let before = &out[..pos];
    let num1_start = before
        .char_indices()
        .rev()
        .take_while(|&(_, c)| c.is_ascii_digit() || c == '.')
        .last()
        .map(|(i, _)| i);
    let Some(n1_start) = num1_start else {
        return;
    };
    let num1_str = &before[n1_start..];
    let after = &out[pos + marker.len()..];
    let num2_len = after
        .char_indices()
        .take_while(|&(_, c)| c.is_ascii_digit() || c == '.')
        .last()
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    if num2_len == 0 {
        return;
    }
    let num2_str = &after[..num2_len];
    if let (Ok(v1), Ok(v2)) = (num1_str.parse::<f64>(), num2_str.parse::<f64>())
        && v1 > 0.0
        && v1 < v2
    {
        let swapped = format!("{num2_str}{marker}{num1_str}");
        out.replace_range(n1_start..pos + marker.len() + num2_len, &swapped);
    }
}

fn convert_korean_plain_clause_ending_to_polite(clause: &str) -> Option<String> {
    let trimmed = clause.trim_end();
    if !trimmed.ends_with('다') {
        return None;
    }
    if let Some(before_nida) = trimmed.strip_suffix("니다")
        && before_nida.chars().last().is_some_and(|c| {
            let code = c as u32;
            (0xAC00..=0xD7A3).contains(&code) && (code - 0xAC00) % 28 == 17
        })
    {
        return None;
    }
    for (plain_suf, polite_suf) in [
        ("아니다", "아닙니다"),
        ("한다", "합니다"),
        ("된다", "됩니다"),
        ("이다", "입니다"),
        ("있다", "있습니다"),
        ("없다", "없습니다"),
        ("같다", "같습니다"),
        ("좋다", "좋습니다"),
        ("많다", "많습니다"),
        ("적다", "적습니다"),
        ("작다", "작습니다"),
        ("높다", "높습니다"),
        ("낮다", "낮습니다"),
        ("넓다", "넓습니다"),
        ("좁다", "좁습니다"),
        ("않다", "않습니다"),
        ("본다", "봅니다"),
        ("온다", "옵니다"),
        ("간다", "갑니다"),
        ("준다", "줍니다"),
        ("난다", "납니다"),
        ("진다", "집니다"),
    ] {
        if let Some(stem) = trimmed.strip_suffix(plain_suf) {
            return Some(format!("{stem}{polite_suf}"));
        }
    }
    let before_da = trimmed.strip_suffix('다')?;
    let last_ch = before_da.chars().last()?;
    let code = last_ch as u32;
    if !(0xAC00..=0xD7A3).contains(&code) {
        return None;
    }
    let jong = (code - 0xAC00) % 28;
    if jong == 20 {
        return Some(format!("{before_da}습니다"));
    }
    if let Some(stem_before_neun) = before_da.strip_suffix('는')
        && stem_before_neun
            .chars()
            .last()
            .is_some_and(has_korean_final_consonant)
    {
        return Some(format!("{stem_before_neun}습니다"));
    }
    let stem_prefix = &before_da[..before_da.len() - last_ch.len_utf8()];
    if jong == 0 {
        let with_b = char::from_u32(code + 17)?;
        return Some(format!("{stem_prefix}{with_b}니다"));
    }
    if jong == 4 && !matches!(last_ch, '는' | '은' | '인' | '운') {
        let with_b = char::from_u32(code - 4 + 17)?;
        return Some(format!("{stem_prefix}{with_b}니다"));
    }
    None
}

fn convert_korean_plain_endings_to_polite(out: &mut String) {
    let mut result = String::with_capacity(out.len() + 16);
    let mut rest = out.as_str();
    while !rest.is_empty() {
        let next_delim = rest
            .char_indices()
            .find(|&(idx, c)| {
                matches!(c, '.' | '!' | '\n')
                    || rest[idx..].starts_with(" —")
                    || rest[idx..].starts_with(" –")
            });
        match next_delim {
            Some((idx, ch)) => {
                let delim_len = if rest[idx..].starts_with(" —") || rest[idx..].starts_with(" –") {
                    rest[idx..]
                        .chars()
                        .take(2)
                        .map(|c| c.len_utf8())
                        .sum::<usize>()
                } else {
                    ch.len_utf8()
                };
                let chunk = &rest[..idx];
                if let Some(polite) = convert_korean_plain_clause_ending_to_polite(chunk) {
                    result.push_str(&polite);
                } else {
                    result.push_str(chunk);
                }
                result.push_str(&rest[idx..idx + delim_len]);
                rest = &rest[idx + delim_len..];
            }
            None => {
                if let Some(polite) = convert_korean_plain_clause_ending_to_polite(rest) {
                    result.push_str(&polite);
                } else {
                    result.push_str(rest);
                }
                break;
            }
        }
    }
    *out = result;
}

fn strip_redundant_english_gloss_parens(out: &mut String) {
    loop {
        let lower = out.to_ascii_lowercase();
        let Some(pos) = lower.find(" (english:") else {
            break;
        };
        let after_marker = pos + " (english:".len();
        let Some(rel_close) = out[after_marker..].find(')') else {
            break;
        };
        let close_idx = after_marker + rel_close;
        let inner = out[after_marker..close_idx].trim();
        let before_lower = out[..pos].trim_end().to_ascii_lowercase();
        let kept: Vec<&str> = inner
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty() && !before_lower.ends_with(&item.to_ascii_lowercase()))
            .collect();
        if kept.is_empty() {
            out.replace_range(pos..=close_idx, "");
        } else {
            let replacement = format!(" ({})", kept.join(", "));
            out.replace_range(pos..=close_idx, &replacement);
        }
    }
}

fn strip_redundant_japanese_gloss_parens(out: &mut String) {
    for (open_pat, close_ch) in [
        ("（日本語：", '）'),
        ("（日本語:", '）'),
        ("(日本語：", ')'),
        ("(日本語:", ')'),
        (" (Japanese:", ')'),
        ("（Japanese:", '）'),
        (" (japanese:", ')'),
        ("（japanese:", '）'),
    ] {
        loop {
            let Some(pos) = out.find(open_pat) else {
                break;
            };
            let after_marker = pos + open_pat.len();
            let Some(rel_close) = out[after_marker..].find(close_ch) else {
                break;
            };
            let close_idx = after_marker + rel_close;
            let inner = out[after_marker..close_idx].trim();
            let before_trimmed = out[..pos].trim_end();
            if !inner.is_empty()
                && (before_trimmed.ends_with(inner)
                    || before_trimmed
                        .to_ascii_lowercase()
                        .ends_with(&inner.to_ascii_lowercase()))
            {
                let close_end = close_idx + close_ch.len_utf8();
                out.replace_range(pos..close_end, "");
            } else {
                break;
            }
        }
    }
}

pub fn postprocess_translation_output(
    source_text: &str,
    target_language: &str,
    style: &str,
    mut out: String,
) -> String {
    let norm_target = normalize_target_language_for_hy_mt2(target_language);
    let src_trimmed = source_text.trim();

    // Pre-repair markers and hallucinated URLs so Korean narration & particle rules see clean `]]` closers.
    strip_hallucinated_marker_urls(source_text, &mut out);
    repair_inline_markers(source_text, &mut out);

    // 1. Target-specific rules for Korean outputs ONLY (zero cross-language interference).
    if norm_target == "Korean" {
        normalize_korean_japanese_interpunct(&mut out);
        if !src_trimmed.contains(['"', '“', '”', '「', '」', '『', '』', '«', '»', '„']) {
            let t = out.trim();
            if t.chars().count() >= 25 {
                let unwrapped = if t.starts_with('“')
                    && t.ends_with('”')
                    && t.matches('“').count() == 1
                    && t.matches('”').count() == 1
                {
                    Some(&t['“'.len_utf8()..t.len() - '”'.len_utf8()])
                } else if t.starts_with('「')
                    && t.ends_with('」')
                    && t.matches('「').count() == 1
                    && t.matches('」').count() == 1
                {
                    Some(&t['「'.len_utf8()..t.len() - '」'.len_utf8()])
                } else if t.starts_with('"') && t.ends_with('"') && t.matches('"').count() == 2 {
                    Some(&t[1..t.len() - 1])
                } else {
                    None
                };
                if let Some(inner) = unwrapped {
                    out = inner.trim().to_string();
                }
            }
        }
        if out.starts_with("already ") {
            out = out.replacen("already ", "이미 ", 1);
        }
        if out.contains("ような") && !source_text.contains("ような") {
            out = out.replace("ような", "");
        } else if out.ends_with("ような?”") || out.ends_with("ような?」") {
            out = out.replace("ような", "것 같기도 하고");
        }
        if out.contains("上的") && !source_text.contains("上的") {
            out = out.replace("서버上的", "서버상의").replace("上的", "상의");
        }
        if out.contains("アワード") && !source_text.contains("アワード") {
            out = out.replace("アワード", "어워드");
        }
        if source_text.contains("移植") && out.contains("移植") {
            out = out.replace("에移植", "에 이식").replace("移植", "이식");
        }
        if source_text.to_ascii_lowercase().contains("hereby") && out.contains(" 본으로 ") {
            out = out.replace(" 본으로 ", " 이로써 ");
        }

        // Normalize Japanese/Western dialogue quote characters to Korean typography.
        if src_trimmed.starts_with('「') && src_trimmed.ends_with('」') {
            let inner = out
                .trim()
                .trim_start_matches(['「', '“', '"', '‘', '«'])
                .trim_end_matches(['」', '”', '"', '’', '»']);
            out = format!("“{inner}”");
        } else if (src_trimmed.starts_with('（') && src_trimmed.ends_with('）'))
            || (src_trimmed.starts_with('『') && src_trimmed.ends_with('』'))
        {
            let inner = out
                .trim()
                .trim_start_matches(['（', '(', '『', '‘', '“', '"'])
                .trim_end_matches(['）', ')', '』', '’', '”', '"']);
            out = format!("‘{inner}’");
        }

        // General numeracy and morphological normalization
        fix_english_billion_to_korean(source_text, &mut out);
        fix_korean_inverted_rating_scale(source_text, &mut out);
        fix_korean_code_token_particles(&mut out);
        dedupe_tautological_korean_apposition(source_text, &mut out);
        fix_korean_morphology_pure(&mut out);

        let is_dialogue = is_dialogue_segment(source_text);
        let is_bullet = split_list_bullet_prefix(source_text).is_some();
        let is_ui_polite = style.trim() == "ui_polite"
            || (!is_bullet && is_short_ui_polite_notice(source_text, &out, style));
        if is_dialogue {
            if crate::ai::detect_dialogue_register(source_text)
                == crate::ai::DialogueRegister::Casual
            {
                enforce_casual_korean_dialogue(&mut out);
            }
        } else if is_ui_polite {
            convert_korean_plain_endings_to_polite(&mut out);
            fix_korean_morphology_pure(&mut out);
        } else {
            normalize_korean_narration_endings(&mut out);
            if style.trim() == "novel"
                && !source_has_prohibition_or_request(source_text)
                && out.contains("주세요")
            {
                let mut rebuilt = String::with_capacity(out.len());
                let mut dq_depth = 0usize;
                let mut sq_depth = 0usize;
                let mut idx = 0usize;
                while idx < out.len() {
                    let rest = &out[idx..];
                    let ch = rest.chars().next().unwrap();
                    match ch {
                        '“' | '「' => {
                            dq_depth += 1;
                            rebuilt.push(ch);
                            idx += ch.len_utf8();
                        }
                        '”' | '」' => {
                            dq_depth = dq_depth.saturating_sub(1);
                            rebuilt.push(ch);
                            idx += ch.len_utf8();
                        }
                        '‘' | '『' => {
                            sq_depth += 1;
                            rebuilt.push(ch);
                            idx += ch.len_utf8();
                        }
                        '’' | '』' => {
                            sq_depth = sq_depth.saturating_sub(1);
                            rebuilt.push(ch);
                            idx += ch.len_utf8();
                        }
                        _ if dq_depth == 0
                            && sq_depth == 0
                            && rest.starts_with("주세요")
                            && rest["주세요".len()..].starts_with(['.', '!', '…']) =>
                        {
                            let prev_ch = rebuilt.chars().last();
                            if prev_ch == Some(' ') {
                                rebuilt.push_str("달라");
                            } else if prev_ch.is_some_and(|p| ('가'..='힣').contains(&p)) {
                                rebuilt.push_str(" 달라");
                            } else {
                                rebuilt.push_str("주세요");
                            }
                            idx += "주세요".len();
                        }
                        _ => {
                            rebuilt.push(ch);
                            idx += ch.len_utf8();
                        }
                    }
                }
                out = rebuilt;
            }
            if split_list_bullet_prefix(source_text).is_some()
                && !source_text.contains('\n')
                && !source_has_prohibition_or_request(source_text)
                && out.contains("하세요")
            {
                let mut fixed_bullet = String::with_capacity(out.len());
                let mut rest_b = out.as_str();
                while let Some(pos) = rest_b.find("하세요") {
                    let prefix = &rest_b[..pos];
                    let after = &rest_b[pos + "하세요".len()..];
                    fixed_bullet.push_str(prefix);
                    let ok_boundary = after.is_empty()
                        || after.starts_with(['.', '!', ' ', '(', '[', '\n', ',', ';']);
                    if ok_boundary {
                        if is_korean_hada_adjective_stem(prefix) {
                            fixed_bullet.push_str("하다");
                        } else {
                            fixed_bullet.push_str("한다");
                        }
                    } else {
                        fixed_bullet.push_str("하세요");
                    }
                    rest_b = after;
                }
                fixed_bullet.push_str(rest_b);
                out = fixed_bullet;
            }
            if split_list_bullet_prefix(source_text).is_some()
                && !source_text.contains('\n')
                && !source_has_prohibition_or_request(source_text)
                && out.contains("지 마세요")
            {
                let mut fixed_maseyo = String::with_capacity(out.len());
                let mut rest_m = out.as_str();
                while let Some(pos) = rest_m.find("지 마세요") {
                    let prefix = &rest_m[..pos];
                    let after = &rest_m[pos + "지 마세요".len()..];
                    fixed_maseyo.push_str(prefix);
                    let ok_boundary = after.is_empty()
                        || after.starts_with(['.', '!', ' ', '(', '[', '\n', ',', ';']);
                    if ok_boundary {
                        fixed_maseyo.push_str("지 않는다");
                    } else {
                        fixed_maseyo.push_str("지 마세요");
                    }
                    rest_m = after;
                }
                fixed_maseyo.push_str(rest_m);
                out = fixed_maseyo;
            }
            if split_list_bullet_prefix(source_text).is_some()
                && !source_text.contains('\n')
                && !source_has_prohibition_or_request(source_text)
                && out.contains("하기")
            {
                let mut fixed_hagi = String::with_capacity(out.len());
                let mut rest_h = out.as_str();
                while let Some(pos) = rest_h.find("하기") {
                    let prefix = &rest_h[..pos];
                    let after = &rest_h[pos + "하기".len()..];
                    fixed_hagi.push_str(prefix);
                    let mut rev = prefix.chars().rev();
                    let last_hangul = rev.next().is_some_and(|c| ('가'..='힣').contains(&c));
                    let prev_ok = rev
                        .next()
                        .is_none_or(|c| ('가'..='힣').contains(&c) || c.is_whitespace());
                    let after_after_dot = after.strip_prefix('.').unwrap_or(after);
                    let ok_after = after.is_empty()
                        || after == "."
                        || after_after_dot.starts_with(" (#")
                        || after_after_dot.starts_with(" ([#")
                        || after_after_dot.starts_with(" (http")
                        || after_after_dot.starts_with(" ([http")
                        || after_after_dot.starts_with(" (@")
                        || after_after_dot.starts_with(" [")
                        || (after_after_dot.starts_with(" (")
                            && strip_parenthetical_metadata_for_audit(after_after_dot)
                                .trim_end_matches(['.', '!', '\n', ' '])
                                .is_empty());
                    if last_hangul
                        && prev_ok
                        && !prefix.ends_with("더")
                        && !is_korean_hada_adjective_stem(prefix)
                        && ok_after
                    {
                        fixed_hagi.push_str("한다");
                    } else {
                        fixed_hagi.push_str("하기");
                    }
                    rest_h = after;
                }
                fixed_hagi.push_str(rest_h);
                out = fixed_hagi;
            }
            fix_korean_morphology_pure(&mut out);
        }
    }

    // 2. Universal repairs applied across ALL source <-> target language pairs
    strip_hallucinated_marker_urls(source_text, &mut out);
    if norm_target == "English" {
        if out.contains("slot slots") {
            out = out.replace("slot slots", "slots");
        }
        strip_redundant_english_gloss_parens(&mut out);
    } else if norm_target == "Japanese" {
        strip_redundant_japanese_gloss_parens(&mut out);
    }
    repair_inline_markers(source_text, &mut out);
    strip_hallucinated_marker_urls(source_text, &mut out);
    strip_spurious_question_mark(source_text, &mut out);
    if !src_trimmed.starts_with(['"', '“', '”', '‘', '’', '「', '」', '『', '』']) {
        let trimmed_start = out.trim_start();
        if let Some(first_ch) = trimmed_start.chars().next() {
            let remove_stray = matches!(first_ch, '”' | '’' | '」' | '』')
                || (first_ch == '“' && out.matches('“').count() > out.matches('”').count())
                || (first_ch == '"' && out.matches('"').count() % 2 == 1);
            if remove_stray {
                out = trimmed_start[first_ch.len_utf8()..]
                    .trim_start()
                    .to_string();
            }
        }
    }
    if !source_text.contains('\n')
        && let Some((bullet, src_body)) = split_list_bullet_prefix(source_text)
    {
        let ko_bullet = if norm_target == "Korean" && bullet.trim() == "・" {
            "· "
        } else {
            bullet
        };
        let trimmed_out = out.trim_start();
        if let Some((scope_prefix, _)) = split_changelog_scope_prefix(src_body) {
            let mut clean_out = trimmed_out
                .strip_prefix("- ")
                .or_else(|| trimmed_out.strip_prefix("* "))
                .or_else(|| trimmed_out.strip_prefix("• "))
                .or_else(|| trimmed_out.strip_prefix("· "))
                .or_else(|| trimmed_out.strip_prefix("・ "))
                .or_else(|| trimmed_out.strip_prefix('・'))
                .unwrap_or(trimmed_out)
                .trim_start();
            let scope_tag = scope_prefix.trim();
            if clean_out.len() >= scope_tag.len()
                && clean_out.is_char_boundary(scope_tag.len())
                && clean_out[..scope_tag.len()].eq_ignore_ascii_case(scope_tag)
            {
                let after_scope = &clean_out[scope_tag.len()..];
                if after_scope.is_empty() || after_scope.starts_with(char::is_whitespace) {
                    clean_out = after_scope.trim_start();
                }
            }
            if !clean_out.is_empty() {
                out = format!("{ko_bullet}{scope_prefix}{clean_out}");
            }
        } else if !trimmed_out.is_empty() && split_list_bullet_prefix(trimmed_out).is_none() {
            out = format!("{ko_bullet}{trimmed_out}");
        }
    }
    out
}

fn strip_hallucinated_marker_urls(source_text: &str, out: &mut String) {
    if source_text.contains("http://") || source_text.contains("https://") {
        return;
    }
    if !out.contains("http://") && !out.contains("https://") {
        return;
    }
    for pat in ["](https://", "](http://", "]https://", "]http://"] {
        while let Some(pos) = out.find(pat) {
            let url_start = pos + 1;
            let rest = &out[url_start..];
            let starts_with_paren = rest.starts_with('(');
            let scan_from = if starts_with_paren { 1 } else { 0 };
            let rel_end = rest[scan_from..]
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            ')' | ']' | '」' | '』' | '"' | '\'' | '’' | '”' | '<' | '>'
                        )
                        || !c.is_ascii()
                })
                .map(|i| scan_from + i)
                .unwrap_or(rest.len());
            let mut remove_end = url_start + rel_end;
            if rest[rel_end..].starts_with(')') {
                if starts_with_paren {
                    remove_end += 1;
                } else {
                    let before = &out[..url_start];
                    let opens = before.matches('(').count();
                    let closes = before.matches(')').count();
                    if opens <= closes {
                        remove_end += 1;
                    }
                }
            }
            out.replace_range(url_start..remove_end, "");
        }
    }
}

#[allow(dead_code)]
pub fn preserve_outer_dialogue_quotes(source_text: &str, translated: String) -> String {
    preserve_outer_dialogue_quotes_for_target(source_text, "Korean", translated)
}

pub fn preserve_outer_dialogue_quotes_for_target(
    source_text: &str,
    norm_target: &str,
    translated: String,
) -> String {
    let src = source_text.trim();
    let out = translated.trim();
    if src.is_empty() || out.is_empty() {
        return translated;
    }
    let quote_pair = if norm_target == "Korean" {
        [
            ('「', '」', '“', '”'),
            ('『', '』', '‘', '’'),
            ('“', '”', '“', '”'),
            ('"', '"', '“', '”'),
        ]
    } else if norm_target == "Japanese" {
        [
            ('「', '」', '「', '」'),
            ('『', '』', '『', '』'),
            ('“', '”', '「', '」'),
            ('"', '"', '「', '」'),
        ]
    } else {
        [
            ('「', '」', '"', '"'),
            ('『', '』', '\'', '\''),
            ('“', '”', '"', '"'),
            ('"', '"', '"', '"'),
        ]
    }
    .into_iter()
    .find(|&(open, close, _, _)| {
        src.starts_with(open)
            && src.ends_with(close)
            && src.chars().filter(|&c| c == open).count() == 1
            && src.chars().filter(|&c| c == close).count() == 1
    });
    let Some((_, _, tgt_open, tgt_close)) = quote_pair else {
        return translated;
    };
    const ANY_OPEN: [char; 5] = ['「', '『', '“', '"', '‘'];
    const ANY_CLOSE: [char; 5] = ['」', '』', '”', '"', '’'];
    if out.starts_with(ANY_OPEN) || out.ends_with(ANY_CLOSE) {
        return translated;
    }
    format!("{tgt_open}{out}{tgt_close}")
}

fn estimate_max_output_tokens_for_prompt(
    source_token_len: u32,
    _source_text: &str,
    _norm_target: &str,
    ctx_size: u32,
) -> u32 {
    let dynamic_cap = ((source_token_len as f64) * 2.4).ceil() as u32;
    dynamic_cap.clamp(48, ctx_size.saturating_sub(256).max(48))
}

#[allow(dead_code)]
fn estimate_max_output_tokens(source: &str, ctx_size: u32) -> u32 {
    let chars = source.chars().count() as u32;
    let est = if chars <= 60 {
        chars.saturating_mul(2).saturating_add(48)
    } else {
        chars.saturating_mul(2).saturating_add(96)
    };
    est.clamp(64, ctx_size.saturating_sub(256).max(64))
}

pub fn find_spec(id_or_name: &str) -> Option<&'static HyMt2ModelSpec> {
    let needle = id_or_name.trim();
    if needle.is_empty() {
        return None;
    }
    HY_MT2_CATALOG.iter().find(|spec| {
        spec.id.eq_ignore_ascii_case(needle)
            || spec.tier.eq_ignore_ascii_case(needle)
            || spec.filename.eq_ignore_ascii_case(needle)
    })
}

#[derive(Debug, Clone)]
pub struct GgmlDeviceCandidate {
    pub index: usize,
    pub name: String,
    pub description: String,
    pub backend: String,
    pub is_discrete: bool,
    pub memory_total_mb: u64,
}

#[derive(Debug, Clone)]
struct DxgiAdapterInfo {
    name: String,
    vendor_id: u32,
    dedicated_vram_mb: u64,
    shared_vram_mb: u64,
}

pub fn is_software_gpu_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("microsoft basic render")
        || lower.contains("llvmpipe")
        || lower.contains("swiftshader")
        || lower.contains("lavapipe")
        || lower.contains("software renderer")
        || lower.contains("warp")
}

pub fn detect_gpu_vendor(name: &str, pci_vendor_id: Option<u32>) -> &'static str {
    if let Some(vid) = pci_vendor_id {
        match vid {
            0x10DE => return "nvidia",
            0x1002 => return "amd",
            0x8086 => return "intel",
            _ => {}
        }
    }
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return "none";
    }
    if lower.contains("nvidia")
        || lower.contains("geforce")
        || lower.contains("rtx")
        || lower.contains("gtx")
        || lower.contains("quadro")
        || lower.contains("tesla")
        || lower.contains("titan")
        || lower.contains("mx150")
        || lower.contains("mx250")
        || lower.contains("mx350")
        || lower.contains("mx450")
        || lower.contains("mx550")
        || lower.contains("mx570")
    {
        return "nvidia";
    }
    if lower.contains("amd") || lower.contains("radeon") || lower.contains("rx ") {
        return "amd";
    }
    if lower.contains("intel")
        || lower.contains("arc")
        || lower.contains("iris")
        || lower.contains("uhd graphics")
        || lower.contains("hd graphics")
    {
        return "intel";
    }
    "other"
}

fn is_known_amd_apu_name(gpu_lower: &str) -> bool {
    if gpu_lower.contains("rx ") || gpu_lower.contains("instinct") {
        return false;
    }
    gpu_lower.contains("780m")
        || gpu_lower.contains("760m")
        || gpu_lower.contains("740m")
        || gpu_lower.contains("680m")
        || gpu_lower.contains("660m")
        || gpu_lower.contains("880m")
        || gpu_lower.contains("890m")
        || gpu_lower.contains("vega")
        || gpu_lower.contains("radeon(tm) graphics")
        || gpu_lower.contains("radeon graphics")
}

fn is_known_intel_igpu_name(gpu_lower: &str) -> bool {
    if gpu_lower.contains("arc a") || gpu_lower.contains("arc b") || gpu_lower.contains("arc pro") {
        return false;
    }
    gpu_lower.contains("uhd")
        || gpu_lower.contains("iris")
        || gpu_lower.contains("hd graphics")
        || gpu_lower.contains("intel(r) graphics")
}

fn is_discrete_dxgi_adapter(adapter: &DxgiAdapterInfo) -> bool {
    let vendor = detect_gpu_vendor(&adapter.name, Some(adapter.vendor_id));
    let lower = adapter.name.to_ascii_lowercase();
    match vendor {
        "nvidia" => true,
        "intel" => adapter.dedicated_vram_mb >= 1_024 && !is_known_intel_igpu_name(&lower),
        "amd" => {
            if is_known_amd_apu_name(&lower) {
                return false;
            }
            if !lower.contains("rx ")
                && !lower.contains("pro ")
                && !lower.contains(" r9 ")
                && !lower.contains(" r7 ")
                && adapter.dedicated_vram_mb <= 4_096
                && adapter.shared_vram_mb > adapter.dedicated_vram_mb
            {
                return false;
            }
            adapter.dedicated_vram_mb >= 1_024
        }
        _ => adapter.dedicated_vram_mb >= 1_024,
    }
}

pub fn select_best_ggml_gpu(candidates: &[GgmlDeviceCandidate]) -> Option<GgmlDeviceCandidate> {
    candidates
        .iter()
        .filter(|c| !is_software_gpu_name(&c.name) && !is_software_gpu_name(&c.description))
        .max_by_key(|c| {
            let label = if c.description.trim().is_empty() {
                c.name.as_str()
            } else {
                c.description.as_str()
            };
            let label_lower = label.to_ascii_lowercase();
            let vendor = detect_gpu_vendor(label, None);
            let effective_discrete = if vendor == "nvidia" {
                true
            } else if is_known_amd_apu_name(&label_lower) || is_known_intel_igpu_name(&label_lower)
            {
                false
            } else {
                c.is_discrete
            };
            let discrete_rank = if effective_discrete && c.memory_total_mb >= 512 {
                1u8
            } else {
                0u8
            };
            let b_lower = c.backend.to_ascii_lowercase();
            let backend_rank = if b_lower.contains("cuda") {
                3u8
            } else if b_lower.contains("vulkan") {
                2u8
            } else if b_lower.contains("hip")
                || b_lower.contains("rocm")
                || b_lower.contains("metal")
                || b_lower.contains("sycl")
            {
                1u8
            } else {
                0u8
            };
            let vendor_rank = match vendor {
                "nvidia" => 3u8,
                "amd" => 2u8,
                "intel" => 1u8,
                _ => 0u8,
            };
            (discrete_rank, backend_rank, c.memory_total_mb, vendor_rank)
        })
        .cloned()
}

fn normalize_gpu_match_key(name: &str) -> String {
    let cleaned = name
        .to_ascii_lowercase()
        .replace("(tm)", " ")
        .replace("(r)", " ");
    cleaned
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn match_dxgi_adapter_for_gpu<'a>(
    selected_name: Option<&str>,
    selected_vendor: &str,
    adapters: &'a [DxgiAdapterInfo],
) -> Option<&'a DxgiAdapterInfo> {
    if adapters.is_empty() {
        return None;
    }
    if let Some(sel) = selected_name {
        let sel_key = normalize_gpu_match_key(sel);
        if !sel_key.is_empty() {
            if let Some(exact) = adapters.iter().find(|a| {
                let k = normalize_gpu_match_key(&a.name);
                !k.is_empty() && (k == sel_key || k.contains(&sel_key) || sel_key.contains(&k))
            }) {
                return Some(exact);
            }
            let sel_tokens: HashSet<&str> = sel_key.split_whitespace().collect();
            let best_overlap = adapters
                .iter()
                .filter(|a| {
                    selected_vendor == "none"
                        || detect_gpu_vendor(&a.name, Some(a.vendor_id)) == selected_vendor
                })
                .max_by_key(|a| {
                    let k = normalize_gpu_match_key(&a.name);
                    let overlap = k
                        .split_whitespace()
                        .filter(|tok| sel_tokens.contains(tok))
                        .count();
                    let discrete_bonus = usize::from(is_discrete_dxgi_adapter(a));
                    (overlap, discrete_bonus, a.dedicated_vram_mb)
                });
            if best_overlap.is_some() {
                return best_overlap;
            }
        }
        if selected_vendor != "none"
            && let Some(by_vendor) = adapters
                .iter()
                .filter(|a| detect_gpu_vendor(&a.name, Some(a.vendor_id)) == selected_vendor)
                .max_by_key(|a| {
                    (
                        is_discrete_dxgi_adapter(a),
                        a.dedicated_vram_mb,
                        a.shared_vram_mb,
                    )
                })
        {
            return Some(by_vendor);
        }
    }
    adapters.iter().max_by_key(|a| {
        (
            is_discrete_dxgi_adapter(a),
            a.dedicated_vram_mb,
            a.shared_vram_mb,
        )
    })
}

pub fn resolve_optimal_gpu_layers(
    settings: &AppSettings,
    hw: &HardwareProfile,
    file_size_bytes: u64,
) -> (u32, String) {
    let use_cuda = hw.cuda_available;
    let use_vulkan = !use_cuda
        && hw.vulkan_available
        && (hw.vulkan_compiled || hw.active_backend.starts_with("vulkan"));
    if !settings.hardware_acceleration || (!use_cuda && !use_vulkan) {
        return (0, "cpu(native)".to_string());
    }

    let proto = if use_cuda { "cuda" } else { "vulkan" };
    let vendor_tag = match (hw.gpu_vendor.as_str(), hw.is_discrete_gpu, hw.is_amd_apu) {
        ("nvidia", _, _) => "nvidia",
        (_, _, true) => "amd-apu",
        ("amd", true, _) => "amd",
        ("intel", true, _) => "intel-arc",
        ("intel", false, _) => "intel-igpu",
        _ => "gpu",
    };

    if settings.hy_mt2_gpu_layers >= 0 {
        let explicit = settings.hy_mt2_gpu_layers as u32;
        if explicit == 0 {
            return (0, "cpu(native)".to_string());
        }
        return (explicit, format!("{proto}({vendor_tag}-ngl={explicit})"));
    }

    let model_mb = (file_size_bytes / (1024 * 1024)).max(512);
    let ded_mb = hw.dedicated_vram_mb;

    if hw.is_amd_apu {
        let kv_overhead_mb = if model_mb > 3_000 { 280 } else { 150 };
        if ded_mb == 0 || model_mb + kv_overhead_mb <= ded_mb + 256 {
            return (99, format!("{proto}(amd-apu-ngl=99)"));
        }
        let usable_vram_mb = ded_mb.saturating_sub(kv_overhead_mb).max(768);
        let estimated_total_layers = if model_mb >= 3_600 { 33u64 } else { 29u64 };
        let optimal_layers = ((usable_vram_mb * estimated_total_layers) / model_mb)
            .clamp(8, estimated_total_layers - 1) as u32;
        return (
            optimal_layers,
            format!("{proto}+cpu(amd-hybrid ngl={optimal_layers}/{estimated_total_layers})"),
        );
    }

    if hw.is_discrete_gpu || hw.gpu_vendor == "nvidia" {
        let kv_overhead_mb = if model_mb > 3_500 {
            512
        } else if model_mb > 2_000 {
            320
        } else {
            240
        };
        if ded_mb == 0 || model_mb + kv_overhead_mb <= ded_mb {
            return (99, format!("{proto}({vendor_tag}-ngl=99)"));
        }
        let usable_vram_mb = ded_mb.saturating_sub(kv_overhead_mb).max(768);
        let estimated_total_layers = if model_mb >= 3_600 { 33u64 } else { 29u64 };
        let optimal_layers = ((usable_vram_mb * estimated_total_layers) / model_mb)
            .clamp(8, estimated_total_layers - 1) as u32;
        return (
            optimal_layers,
            format!(
                "{proto}+cpu({vendor_tag}-hybrid ngl={optimal_layers}/{estimated_total_layers})"
            ),
        );
    }

    // Intel / other integrated GPUs (e.g. Iris Xe / UHD report 128 MiB DXGI dedicated + large shared memory).
    let effective_igpu_mb = if ded_mb >= 1_024 {
        ded_mb + 256
    } else if hw.shared_vram_mb > 0 {
        ((hw.shared_vram_mb * 55) / 100).min(4_096).max(ded_mb)
    } else {
        ded_mb
    };
    if effective_igpu_mb == 0 {
        return (0, "cpu(native)".to_string());
    }
    let kv_overhead_mb = if model_mb > 3_000 { 320 } else { 200 };
    if model_mb + kv_overhead_mb <= effective_igpu_mb {
        return (99, format!("{proto}({vendor_tag}-ngl=99)"));
    }
    let usable_vram_mb = effective_igpu_mb.saturating_sub(kv_overhead_mb).max(768);
    let estimated_total_layers = if model_mb >= 3_600 { 33u64 } else { 29u64 };
    let optimal_layers = ((usable_vram_mb * estimated_total_layers) / model_mb)
        .clamp(8, estimated_total_layers - 1) as u32;
    (
        optimal_layers,
        format!("{proto}+cpu({vendor_tag}-hybrid ngl={optimal_layers}/{estimated_total_layers})"),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_compute_decision_summary(
    gpu_vendor: &str,
    is_discrete_gpu: bool,
    cuda_ready: bool,
    vulkan_ready: bool,
    is_amd_apu: bool,
    npu_available: bool,
    npu_name: Option<&str>,
    gpu_name: Option<&str>,
    dedicated_vram_mb: u64,
    shared_vram_mb: u64,
    detected_gpu_count: usize,
) -> String {
    let gpu_label = gpu_name.unwrap_or("GPU 미감지");
    let npu_label = npu_name.unwrap_or("NPU");
    let multi_gpu_note = if detected_gpu_count > 1 {
        " (듀얼/하이브리드 GPU 환경에서 외장 GPU 자동 우선 고정)"
    } else {
        ""
    };

    if cuda_ready {
        format!(
            "NVIDIA CUDA GPU 감지({gpu_label}, 전용 VRAM {dedicated_vram_mb} MiB){multi_gpu_note} → CUDA 네이티브 백엔드로 최고 속도 추론을 수행하며, VRAM 초과 시 GPU+CPU 하이브리드 또는 CPU로 자동 폴백합니다."
        )
    } else if vulkan_ready && gpu_vendor == "nvidia" {
        format!(
            "NVIDIA 외장 GPU 감지({gpu_label}, 전용 VRAM {dedicated_vram_mb} MiB){multi_gpu_note} → 별도 CUDA 설치 없이 Vulkan 1.4 GPU 가속(Tensor Core CoopMat2 지원)으로 실행하며, VRAM 초과 시 GPU+CPU 하이브리드 분할 또는 CPU로 자동 폴백합니다."
        )
    } else if vulkan_ready && gpu_vendor == "amd" && is_discrete_gpu {
        format!(
            "AMD Radeon 외장 GPU 감지({gpu_label}, 전용 VRAM {dedicated_vram_mb} MiB){multi_gpu_note} → Vulkan GPU 가속을 우선 적용하며, VRAM 초과 시 GPU+CPU 하이브리드 또는 CPU로 자동 폴백합니다."
        )
    } else if vulkan_ready && is_amd_apu {
        if npu_available {
            format!(
                "AMD APU 감지({gpu_label}, 전용 UMA {dedicated_vram_mb} MiB + 공유 {shared_vram_mb} MiB / {npu_label} 감지) → GGUF 양자화 연산은 NPU(INT8 전용)보다 메모리 대역폭이 높은 Radeon Vulkan iGPU를 우선 사용하며, 2GB 이하 모델(1.8B)은 iGPU 100% 오프로드, 7B 모델은 WDDM 스와핑 방지를 위해 Radeon iGPU + Ryzen CPU 하이브리드 분할 가속을 자동 적용합니다."
            )
        } else {
            format!(
                "AMD APU 감지({gpu_label}, 전용 UMA {dedicated_vram_mb} MiB + 공유 {shared_vram_mb} MiB) → 2GB 이하 모델은 Radeon Vulkan iGPU 100% 가속, 대용량(7B) 모델은 Radeon iGPU + Ryzen CPU 하이브리드 분할 가속을 자동 적용합니다."
            )
        }
    } else if vulkan_ready && gpu_vendor == "intel" && is_discrete_gpu {
        format!(
            "Intel Arc 외장 GPU 감지({gpu_label}, 전용 VRAM {dedicated_vram_mb} MiB){multi_gpu_note} → Vulkan GPU 가속을 우선 적용하며, VRAM 초과 시 GPU+CPU 하이브리드 또는 CPU로 자동 폴백합니다."
        )
    } else if vulkan_ready && gpu_vendor == "intel" && !is_discrete_gpu {
        format!(
            "Intel 내장 GPU 감지({gpu_label}, 공유 메모리 {shared_vram_mb} MiB) → Vulkan 내장 GPU 가속을 자동 적용하며, 대용량 모델은 CPU 하이브리드 분할로 안전하게 실행합니다."
        )
    } else if vulkan_ready {
        format!(
            "GPU 감지({gpu_label}, 전용 VRAM {dedicated_vram_mb} MiB){multi_gpu_note} → Vulkan GPU 가속을 우선 적용하며, 실패 시 CPU 네이티브로 자동 폴백합니다."
        )
    } else if npu_available {
        format!(
            "GPU 가속 비활성 · {npu_label} 감지 → CPU 다중 명령어셋(SSE2~AVX-512 자동 선택) 네이티브 모드로 실행합니다."
        )
    } else {
        "CPU 네이티브 다중 스레드 추론 모드(SSE2/SSE4.2/AVX/AVX2/AVX-VNNI/AVX-512 자동 선택)로 모든 PC에서 안전하게 동작합니다.".to_string()
    }
}

pub fn recommend_hardware_tier_ext(
    total_ram_mb: u64,
    dedicated_vram_mb: u64,
    shared_vram_mb: u64,
    gpu_vendor: &str,
    is_discrete_gpu: bool,
    is_amd_apu: bool,
    npu_available: bool,
) -> (&'static str, &'static str, String) {
    let vendor_label = match gpu_vendor {
        "nvidia" => "NVIDIA GeForce",
        "amd" => "AMD Radeon",
        "intel" => "Intel Arc",
        _ => "외장",
    };
    if dedicated_vram_mb >= 7_800 || (dedicated_vram_mb >= 6_000 && total_ram_mb >= 20_000) {
        return (
            "7b-q4_k_m",
            HY_MT2_HIGH_SPEC_MODEL_ID,
            format!(
                "고성능 {vendor_label} GPU 감지(전용 VRAM {dedicated_vram_mb} MiB) → Hy-MT2-7B Q4_K_M 권장"
            ),
        );
    }
    if (is_discrete_gpu || gpu_vendor == "nvidia") && dedicated_vram_mb >= 3_800 {
        return (
            "1.8b-q4_k_m",
            DEFAULT_HY_MT2_MODEL_ID,
            format!(
                "{vendor_label} 외장 GPU 감지(전용 VRAM {dedicated_vram_mb} MiB) → 초고속 주력 Hy-MT2 1.8B(Q4_K_M/Q6_K) 100% GPU 가속 권장 (7B 모델은 자동 하이브리드 분할 지원)"
            ),
        );
    }
    if is_amd_apu && total_ram_mb >= 12_000 {
        let npu_tag = if npu_available { " + Ryzen AI NPU" } else { "" };
        return (
            "1.8b-q4_k_m",
            DEFAULT_HY_MT2_MODEL_ID,
            format!(
                "AMD Ryzen APU{npu_tag} 감지(UMA 전용 {dedicated_vram_mb} MiB / 공유 {shared_vram_mb} MiB) → 초고속 주력 Hy-MT2 1.8B Q4_K_M(2GB UMA 내장그래픽 호환) 권장"
            ),
        );
    }
    recommend_hardware_tier(total_ram_mb, dedicated_vram_mb)
}

pub fn recommend_hardware_tier(
    total_ram_mb: u64,
    dedicated_vram_mb: u64,
) -> (&'static str, &'static str, String) {
    if dedicated_vram_mb >= 7_800 || (dedicated_vram_mb >= 6_000 && total_ram_mb >= 20_000) {
        (
            "7b-q4_k_m",
            HY_MT2_HIGH_SPEC_MODEL_ID,
            format!("고성능 GPU 감지(전용 VRAM {dedicated_vram_mb} MiB) → Hy-MT2-7B Q4_K_M 권장"),
        )
    } else if total_ram_mb >= 6_500 {
        (
            "1.8b-q4_k_m",
            DEFAULT_HY_MT2_MODEL_ID,
            format!("표준 데스크톱 메모리({total_ram_mb} MiB RAM) → Hy-MT2-1.8B Q4_K_M 권장"),
        )
    } else if total_ram_mb >= 3_500 {
        (
            "1.8b-1.25bit",
            HY_MT2_LIGHT_MODEL_ID,
            format!(
                "저용량 메모리({total_ram_mb} MiB RAM) → 경량 모델(1.8B 초경량) 또는 클라우드 API 병행 권장"
            ),
        )
    } else {
        (
            "api-fallback",
            DEFAULT_HY_MT2_MODEL_ID,
            format!(
                "시스템 메모리({total_ram_mb} MiB RAM)가 부족하여 클라우드 API 폴백을 권장합니다"
            ),
        )
    }
}

fn default_cpu_threads() -> i32 {
    let logical = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    (logical / 2).clamp(2, 12) as i32
}

fn default_batch_threads(decode_threads: i32) -> i32 {
    let logical = std::thread::available_parallelism()
        .map(|n| n.get() as i32)
        .unwrap_or(decode_threads);
    // Use up to 75% of logical threads (e.g. 12 threads on 8C/16T AMD Ryzen) for fast prompt prefill.
    ((logical * 3) / 4).max(decode_threads).clamp(2, 16)
}

fn hf_download_url(repo: &str, filename: &str) -> String {
    format!("https://huggingface.co/{repo}/resolve/main/{filename}")
}

fn partial_model_path(final_path: &Path) -> PathBuf {
    let name = final_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("model.gguf");
    final_path.with_file_name(format!("{name}.part"))
}

fn percent_of(done: u64, total: u64) -> f64 {
    if total == 0 {
        return 0.0;
    }
    ((done as f64 / total as f64) * 100.0).clamp(0.0, 100.0)
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("파일 열기 실패: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        use std::io::Read;
        let read = file
            .read(&mut buf)
            .map_err(|e| format!("해시 계산 중 파일 읽기 오류: {e}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(target_os = "windows")]
fn is_vulkan_loader_present() -> bool {
    use windows::Win32::Foundation::FreeLibrary;
    use windows::Win32::System::LibraryLoader::LoadLibraryW;
    use windows::core::w;
    match unsafe { LoadLibraryW(w!("vulkan-1.dll")) } {
        Ok(module) if !module.is_invalid() => {
            let _ = unsafe { FreeLibrary(module) };
            true
        }
        _ => false,
    }
}

#[cfg(target_os = "windows")]
fn ensure_safe_vulkan_env() {
    if !(cfg!(feature = "vulkan") || cfg!(feature = "universal-cpu")) || is_vulkan_loader_present()
    {
        return;
    }
    #[cfg(target_env = "msvc")]
    {
        unsafe extern "C" {
            fn _putenv_s(name: *const std::ffi::c_char, val: *const std::ffi::c_char) -> i32;
        }
        // Tell ggml-backend-reg to skip ggml_backend_vk_reg() so delay-loaded vulkan-1.dll is never touched.
        unsafe {
            let _ = _putenv_s(c"GGML_DISABLE_VULKAN".as_ptr(), c"1".as_ptr());
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn ensure_safe_vulkan_env() {}

#[cfg(target_os = "windows")]
fn query_system_memory_mb() -> (u64, u64) {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) }.is_ok();
    if !ok {
        return (0, 0);
    }
    (
        status.ullTotalPhys / (1024 * 1024),
        status.ullAvailPhys / (1024 * 1024),
    )
}

#[cfg(not(target_os = "windows"))]
fn query_system_memory_mb() -> (u64, u64) {
    if let Ok(meminfo) = fs::read_to_string("/proc/meminfo") {
        let mut total_kb = 0u64;
        let mut avail_kb = 0u64;
        for line in meminfo.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                total_kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
            } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                avail_kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
            }
        }
        return (total_kb / 1024, avail_kb / 1024);
    }
    (0, 0)
}

#[cfg(target_os = "windows")]
fn query_dxgi_adapters() -> Vec<DxgiAdapterInfo> {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
    };
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return Vec::new();
    };
    let mut adapters = Vec::new();
    let mut idx = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
        idx += 1;
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
            continue;
        }
        let name_len = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..name_len])
            .trim()
            .to_string();
        if name.is_empty() || is_software_gpu_name(&name) {
            continue;
        }
        adapters.push(DxgiAdapterInfo {
            name,
            vendor_id: desc.VendorId,
            dedicated_vram_mb: (desc.DedicatedVideoMemory as u64) / (1024 * 1024),
            shared_vram_mb: (desc.SharedSystemMemory as u64) / (1024 * 1024),
        });
    }
    adapters
}

#[cfg(not(target_os = "windows"))]
fn query_dxgi_adapters() -> Vec<DxgiAdapterInfo> {
    Vec::new()
}

#[cfg(target_os = "windows")]
fn read_hklm_reg_sz(subkey: &str, value_name: &str) -> Option<String> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(
            hkey: isize,
            lp_sub_key: *const u16,
            lp_value: *const u16,
            dw_flags: u32,
            pdw_type: *mut u32,
            pv_data: *mut u8,
            pcb_data: *mut u32,
        ) -> i32;
    }
    const HKEY_LOCAL_MACHINE: isize = -2147483646i32 as isize;
    const RRF_RT_REG_SZ: u32 = 0x0000_0002;
    let subkey_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let val_w: Vec<u16> = value_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut buf = [0u16; 256];
    let mut bytes = (buf.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey_w.as_ptr(),
            val_w.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut u8,
            &mut bytes,
        )
    };
    if status != 0 || bytes < 2 {
        return None;
    }
    let u16_len = (bytes as usize / 2).min(buf.len());
    let nul_pos = buf[..u16_len]
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(u16_len);
    let text = String::from_utf16_lossy(&buf[..nul_pos]).trim().to_string();
    (!text.is_empty()).then_some(text)
}

#[cfg(target_os = "windows")]
fn query_cpu_name() -> Option<String> {
    read_hklm_reg_sz(
        r"HARDWARE\DESCRIPTION\System\CentralProcessor\0",
        "ProcessorNameString",
    )
}

#[cfg(not(target_os = "windows"))]
fn query_cpu_name() -> Option<String> {
    None
}

#[cfg(target_os = "windows")]
fn query_npu_device() -> (bool, Option<String>) {
    // Windows ComputeAccelerator device class GUID: {f01a9d53-3ff6-48d2-9f97-c8a7004be10c}
    // Covers AMD Ryzen AI (NPU Compute Accelerator Device / AMD IPU), Intel AI Boost, and Qualcomm Hexagon NPU.
    for idx in 0..8 {
        let key = format!(
            r"SYSTEM\CurrentControlSet\Control\Class\{{f01a9d53-3ff6-48d2-9f97-c8a7004be10c}}\{:04}",
            idx
        );
        if let Some(desc) = read_hklm_reg_sz(&key, "DriverDesc") {
            let ver = read_hklm_reg_sz(&key, "DriverVersion").unwrap_or_default();
            let label = if ver.is_empty() {
                desc
            } else {
                format!("{desc} (v{ver})")
            };
            return (true, Some(label));
        }
    }
    (false, None)
}

#[cfg(not(target_os = "windows"))]
fn query_npu_device() -> (bool, Option<String>) {
    (false, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_tier_recommendation_matches_spec() {
        let (tier, model, _) = recommend_hardware_tier(32_000, 12_288);
        assert_eq!(tier, "7b-q4_k_m");
        assert_eq!(model, HY_MT2_HIGH_SPEC_MODEL_ID);

        let (tier, model, _) = recommend_hardware_tier(14_800, 2_048);
        assert_eq!(tier, "1.8b-q4_k_m");
        assert_eq!(model, DEFAULT_HY_MT2_MODEL_ID);

        let (tier, model, _) = recommend_hardware_tier(4_096, 0);
        assert_eq!(tier, "1.8b-1.25bit");
        assert_eq!(model, HY_MT2_LIGHT_MODEL_ID);

        let (tier, _, _) = recommend_hardware_tier(2_048, 0);
        assert_eq!(tier, "api-fallback");
    }

    #[test]
    fn dialogue_detection_distinguishes_narration_and_quotes() {
        assert!(is_dialogue_segment("「ふん、あんたごときに扱えるの？」"));
        assert!(is_dialogue_segment("『……本当に大丈夫なのか？』"));
        assert!(is_dialogue_segment("\"Don't tell me you're going alone.\""));
        assert!(is_dialogue_segment("（そういう事か）"));
        assert!(!is_dialogue_segment(
            "エルシアは星詠の聖剣を握りしめ、静かに息を吐いた。"
        ));
        assert!(!is_dialogue_segment(
            "Kael sheathed the Astral Blade and looked back."
        ));
        assert!(!is_dialogue_segment("(The Orange Box)"));
        assert!(!is_dialogue_segment("(abbreviated as HL2)"));
        assert!(!is_dialogue_segment(
            "- Stabilized `MaybeUninit::assume_init_ref`.\n- Added support for bare-metal targets."
        ));
    }

    #[test]
    fn wave2_morphological_prose_and_numeracy_tunings_work() {
        // 1. Adjective vs verb `합니다` / `하지 않습니다` + Unicode `-ㅂ니다` + safe `~어요`
        let mut adj = "하나의 전극은 투명합니다. 이 기능은 특별합니다. 이 단계는 필요하지 않습니다. 더욱 그렇습니다. 이 단계는 사용하지 않습니다.".to_string();
        normalize_korean_narration_endings(&mut adj);
        assert_eq!(adj, "하나의 전극은 투명하다. 이 기능은 특별하다. 이 단계는 필요하지 않다. 더욱 그렇다. 이 단계는 사용하지 않는다.");

        let mut verb = "새 코드를 씁니다. 데이터를 보냅니다. 예시를 들어보겠습니다: 파일을 만들어요.".to_string();
        normalize_korean_narration_endings(&mut verb);
        assert_eq!(verb, "새 코드를 쓴다. 데이터를 보낸다. 예시를 들어보겠다: 파일을 만들어요.");

        let mut copula = "조치가 가능합니다: 결론은 《오만과 편견》입니다.".to_string();
        normalize_korean_narration_endings(&mut copula);
        assert_eq!(copula, "조치가 가능하다: 결론은 《오만과 편견》이다.");

        // 2. Soft-wrapped prose vs structured bullets, IPA stripping, and bullet restoration
        let wrapped_doc = "[[img0]] It initializes Vec<T>.\nThis performs allocation and initialization\nin separate steps, because it implements the\nIndex trait.";
        assert!(!segment_needs_line_split(wrapped_doc));
        let pre = preprocess_source_text(wrapped_doc, "한국어", "auto");
        assert!(pre.contains("initialization in separate steps"));
        assert!(pre.contains("implements the Index trait."));

        let bullet_src = "- Added support for tier-2 targets.";
        assert_eq!(
            postprocess_translation_output(bullet_src, "한국어", "auto", "티어 2 대상 지원이 추가되었습니다.".into()),
            "- 티어 2 대상 지원이 추가되었다."
        );

        let ipa_src = "La tour Eiffel [tuʁɛfɛl] est haute de 330\u{00A0}m.";
        let ipa_clean = preprocess_source_text(ipa_src, "한국어", "natural");
        assert_eq!(ipa_clean, "La tour Eiffel est haute de 330 m.");

        // 3. Numeracy (`billion` -> `10억`) and dotted/marker particle repair
        assert_eq!(
            postprocess_translation_output(
                "With 1.5 billion viewers tuning in, llama.cpp runs [[0|vector]].",
                "한국어",
                "natural",
                "1.5억 명이 시청하며, llama.cpp과 [[0|vector]]을 실행합니다.".into()
            ),
            "15억 명이 시청하며, llama.cpp와 [[0|vector]]를 실행한다."
        );
    }

    #[test]
    fn fandom_vdc_dom_code_markers_and_shortcuts_work() {
        // 1. Marker-wrapped literal identifiers & footnotes take 0ms shortcut
        assert_eq!(
            non_translatable_shortcut("[[0|app_config_v1]]").as_deref(),
            Some("[[0|app_config_v1]]")
        );
        assert_eq!(
            non_translatable_shortcut("[[0|[1]]]").as_deref(),
            Some("[[0|[1]]]")
        );
        assert_eq!(
            non_translatable_shortcut("[[img0]] 2026").as_deref(),
            Some("[[img0]] 2026")
        );
        assert!(non_translatable_shortcut("[[img0]] Release Notes").is_none());

        // 2. repair_inline_markers restores corrupted code identifiers while keeping footnotes intact
        let src = "Excerpts ([[0|init_worker_01]]) load [[1|run_task_02a]] via trigger.[[2|[1]]]";
        let mut out = "발췌본 ([[0|init_워커_01]])은 트리거를 통해 [[1|run_task_02]]을 불러온다.[[2|[1]]"
            .to_string();
        repair_inline_markers(src, &mut out);
        assert_eq!(
            out,
            "발췌본 ([[0|init_worker_01]])은 트리거를 통해 [[1|run_task_02a]]을 불러온다.[[2|[1]]]"
        );

        // 3. Universal URL hallucination cleanup (both `](http...` single-bracket and `]](http...`)
        assert_eq!(
            postprocess_translation_output(
                "The library uses [[0|Rust core]], with [[1|GPU engine]].",
                "日本語",
                "natural",
                "このライブラリは[[0|Rust core](https://example.invalid/rust)を使用しており、[[1|GPUエンジン]]https://example.invalid/gpu)が含まれています。".into(),
            ),
            "このライブラリは[[0|Rust core]]を使用しており、[[1|GPUエンジン]]が含まれています。"
        );

        // 4. Korean narration passive `-됩니다` / formal `-줍니다` normalization (morphological, non-dictionary)
        let ai_lead = postprocess_translation_output(
            "The model optimizes attention efficiency and shows strong efficiency.",
            "한국어",
            "polished",
            "모델은 어텐션 효율을 최적화하며 높은 효율을 보여줍니다.".into(),
        );
        assert_eq!(
            ai_lead,
            "모델은 어텐션 효율을 최적화하며 높은 효율을 보여준다."
        );

        // 5. Repaired CJK bracket `》`/`】` before `입니다` + negative `~않습니다`
        assert_eq!(
            postprocess_translation_output(
                "This document describes [[1|HTTP protocol]].",
                "한국어",
                "natural",
                "이 문서는 [[1|HTTP 프로토콜》입니다.".into(),
            ),
            "이 문서는 [[1|HTTP 프로토콜]]이다."
        );
        assert_eq!(
            postprocess_translation_output(
                "This library is written in [[0|Rust]] and is not deprecated.",
                "한국어",
                "natural",
                "이 라이브러리는 [[0|Rust]]로 작성되었으며 폐기되지 않았습니다.".into(),
            ),
            "이 라이브러리는 [[0|Rust]]로 작성되었으며 폐기되지 않았다."
        );
        assert_eq!(
            postprocess_translation_output(
                "The library uses [[0|Rust core]].",
                "日本語",
                "natural",
                "このライブラリは[[0|Rustコア]]】を使用している。".into(),
            ),
            "このライブラリは[[0|Rustコア]]を使用している。"
        );

        // 6. Parallel sentence splitter + prompt & glossary echo guard
        let long_para = "A major update has been released on November 16, 2024 to celebrate the anniversary. It adds plugin support, developer tools, fixes various bugs, and makes modules accessible directly through the menu. There are also a few other changes (e.g. \"High\" shaders and U.S. builds version 1.8 updates) that enable [[1|lightmap]] filtering.[[3|[1]]] Additionally, hardware acceleration improves speed across desktop devices.";
        let split_chunks = split_long_paragraph_sentences(long_para)
            .expect("Long multi-sentence wiki paragraph must split");
        assert!(
            (2..=4).contains(&split_chunks.len()),
            "Unexpected split chunk count: {split_chunks:?}"
        );
        assert!(
            split_chunks
                .iter()
                .any(|c| c.contains("filtering.[[3|[1]]]")),
            "Footnote [[3|[1]]] must stay attached to its ending sentence: {split_chunks:?}"
        );
        assert!(
            !split_chunks
                .iter()
                .any(|c| c.ends_with("e.g.") || c.ends_with("U.S.") || c.ends_with("1.")),
            "Abbreviations and decimals must not trigger splits: {split_chunks:?}"
        );

        assert!(looks_like_prompt_echo(
            long_para,
            "... 마커를 그대로 유지하면서, 배경 정보를 고려하여 [[0|...]] 마커도 보존한 버전으로 번역했다."
        ));
        assert!(looks_like_prompt_echo(
            "Products overview",
            "\"nvidia\"는 \"엔비디아\"로 번역 할 것."
        ));
        assert!(!looks_like_prompt_echo(
            long_para,
            "2024년 11월 16일 대규모 업데이트가 출시되었다."
        ));
    }

    #[test]
    fn outer_quotes_preserved_when_model_drops_them() {
        assert_eq!(
            preserve_outer_dialogue_quotes(
                "「恐れ入ります、カイン様」",
                "죄송합니다, 카인 님".into()
            ),
            "“죄송합니다, 카인 님”"
        );
        assert_eq!(
            preserve_outer_dialogue_quotes("「先輩、行きます！」", "“선배, 갑니다!”".into()),
            "“선배, 갑니다!”"
        );
        assert_eq!(
            preserve_outer_dialogue_quotes(
                "エルシアは微笑んだ。「……そう」",
                "엘시아는 미소 지었다. “……그래.”".into()
            ),
            "엘시아는 미소 지었다. “……그래.”"
        );
    }

    #[test]
    fn anchor_background_keeps_early_shared_terms_across_long_history() {
        let history = vec![
            ContextPair {
                source: "アルカディア帝国の結界が砕け散った。".into(),
                translation: Some("알카디아 제국의 결계가 산산이 부서졌다.".into()),
            },
            ContextPair {
                source: "「くそっ、間に合わなかったか！」".into(),
                translation: Some("“젠장, 제때 오지 못했나!”".into()),
            },
            ContextPair {
                source: "「恐れ入ります、カイン様」".into(),
                translation: Some("“죄송합니다, 카인 님”".into()),
            },
            ContextPair {
                source: "「俺はまだ行くぞ！」".into(),
                translation: Some("“난 아직 갈 거야!”".into()),
            },
            ContextPair {
                source: "冷たい風が吹き抜けていた。".into(),
                translation: Some("차가운 바람이 불어오고 있었다.".into()),
            },
        ];
        let bg = select_background_pairs("「先輩、結界の修復が完了しました！」", &history);
        assert!(
            bg.iter().any(|line| line.contains("アルカディア帝国の結界")
                && line.contains("알카디아 제국의 결계")),
            "Early anchor containing 結界 must be kept in background: {bg:?}"
        );
        assert!(
            bg.iter().any(|line| line.contains("冷たい風")),
            "Most recent line must also be kept: {bg:?}"
        );
    }

    #[test]
    fn single_prompt_preserves_markers_glossary_and_official_style() {
        let glossary = vec![crate::ai::GlossaryRule {
            source: "Hy-MT2".into(),
            aliases: Vec::new(),
            translation: "Hy-MT2".into(),
            alternatives: String::new(),
            do_not_translate: true,
            reading: String::new(),
        }];
        let prompt = format_single_prompt(
            "Download [[0|Hy-MT2]] today [[img0]].",
            "한국어",
            "polished",
            &glossary,
            &[],
        );
        assert!(prompt.contains("\"Hy-MT2\" translates to \"Hy-MT2\""));
        assert!(prompt.contains("preserving [[0|...]] and [[img0]] markers intact"));
        assert!(
            prompt.starts_with("Reference the following translations:\n")
                || prompt.contains(
                    "Translate the following segment into Korean, without additional explanation."
                )
        );

        let literal_prompt =
            format_single_prompt("Download Hy-MT2 today.", "한국어", "literal", &[], &[]);
        assert!(literal_prompt.contains("faithful literal translation"));

        let zh_prompt = format_single_prompt("Hello world", "中文(简体)", "natural", &[], &[]);
        assert_eq!(
            normalize_target_language_for_hy_mt2("中文(简体)"),
            "Chinese"
        );
        assert!(
            zh_prompt.contains("将以下文本翻译为中文"),
            "Unexpected ZH prompt: {zh_prompt}"
        );

        let dialogue_prompt =
            format_single_prompt("「本当に大丈夫なの？」", "한국어", "natural", &[], &[]);
        assert!(dialogue_prompt.contains("[natural colloquial dialogue]"));

        let polite_novel = format_single_prompt(
            "「恐れ入ります、カイン様」",
            "한국어",
            "auto:novel",
            &[],
            &[],
        );
        assert!(polite_novel.contains("respectful tone"));

        let casual_novel = format_single_prompt(
            "「ふん、あんたごときに何ができるんだぜ」",
            "한국어",
            "auto:novel",
            &[],
            &[],
        );
        assert!(casual_novel.contains("informal colloquial"));

        let tech_prompt = format_single_prompt(
            "cargo test --features vulkan",
            "한국어",
            "auto:technical",
            &[],
            &[],
        );
        assert!(!tech_prompt.contains("Style:"));
    }

    #[test]
    fn multilingual_target_scoping_and_glossary_safety_work() {
        // 1. Target-language preset normalization across European & Asian scripts
        assert_eq!(
            normalize_target_language_for_hy_mt2("中文(繁體)"),
            "Traditional Chinese"
        );
        assert_eq!(normalize_target_language_for_hy_mt2("Español"), "Spanish");
        assert_eq!(normalize_target_language_for_hy_mt2("Français"), "French");
        assert_eq!(normalize_target_language_for_hy_mt2("Deutsch"), "German");
        assert_eq!(normalize_target_language_for_hy_mt2("Русский"), "Russian");

        // 2. Korean-only rules must NEVER alter English, Japanese, or Chinese outputs
        assert_eq!(
            postprocess_translation_output(
                "それはすでに完了した。",
                "English",
                "natural",
                "already done.".into(),
            ),
            "already done."
        );
        assert_eq!(
            postprocess_translation_output(
                "“게임 어워드 수상작입니다.”",
                "日本語",
                "natural",
                "「ゲームアワード受賞作です。」".into(),
            ),
            "「ゲームアワード受賞作です。」"
        );

        // 3. Footnote triple-bracket balance
        assert_eq!(
            postprocess_translation_output(
                "2009年[[0|[4]]]に発売。",
                "한국어",
                "natural",
                "2009년[[0|[4]]에 발매.".into(),
            ),
            "2009년[[0|[4]]]에 발매."
        );

        // 4. Script-unique target-language shortcut checks
        assert!(
            already_in_target_language_shortcut("플러그인 3은 2024년 출시된 도구다.", "한국어")
                .is_some()
        );
        assert!(
            already_in_target_language_shortcut("이 도구는 [[0|Plugin 3]]이다.", "한국어")
                .is_none()
        );
        assert!(already_in_target_language_shortcut("このツールはSDKです。", "日本語").is_some());
        assert!(
            already_in_target_language_shortcut("C'est un outil très célèbre.", "English")
                .is_none()
        );

        // 5. Generic glossary per-segment filtering, exact shortcut, pre-sub & echo sanitization
        let nvidia_rule = crate::ai::GlossaryRule {
            source: "nvidia".into(),
            aliases: Vec::new(),
            translation: "엔비디아".into(),
            alternatives: String::new(),
            do_not_translate: false,
            reading: String::new(),
        };
        let filtered_unrelated = filter_segment_glossary(
            "Modern GPUs rely on high-bandwidth memory.",
            std::slice::from_ref(&nvidia_rule),
        );
        assert!(filtered_unrelated.is_empty());

        let filtered_matched = filter_segment_glossary(
            "NVIDIA announced new Rubin GPUs.",
            std::slice::from_ref(&nvidia_rule),
        );
        assert_eq!(filtered_matched.len(), 1);
        assert_eq!(
            glossary_exact_segment_shortcut("NVIDIA", &filtered_matched).as_deref(),
            Some("엔비디아")
        );
        assert_eq!(
            glossary_exact_segment_shortcut("[[0|nvidia]]", &filtered_matched).as_deref(),
            Some("[[0|엔비디아]]")
        );
        assert_eq!(
            apply_glossary_pre_substitute("NVIDIA announced new GPUs.", &filtered_matched),
            "엔비디아 announced new GPUs."
        );
        let mut enforced = "NVIDIA는 새 GPU를 발표했다.".to_string();
        apply_glossary_post_enforce("NVIDIA announced new GPUs.", &mut enforced, &filtered_matched);
        assert_eq!(enforced, "엔비디아는 새 GPU를 발표했다.");

        assert_eq!(
            clean_hy_mt2_output(
                "Reference the following translations:\n\"nvidia\" translates to \"엔비디아\"\nnvidia는 엔비디아로 번역할 것\n엔비디아는 새 아키텍처를 발표했다."
            ),
            "엔비디아는 새 아키텍처를 발표했다."
        );

        // 6. Mixed dialogue + narration split (book title in 『...』 must not count as dialogue)
        let mixed_book = "「今日は随分お早いですね。」\n『吾輩は猫である』は、夏目漱石の長編小説である。";
        assert!(!is_dialogue_segment(mixed_book));
        assert!(segment_needs_line_split(mixed_book));

        // 7. Inline marker URL cleanup & non-translatable checks
        assert_eq!(
            postprocess_translation_output(
                "Use [[0|rustup]] to download Rust.",
                "한국어",
                "natural",
                "[[0|rustup]]https://www.rustup.org)라는 도구를 사용한다.".into(),
            ),
            "[[0|rustup]]라는 도구를 사용한다."
        );
        assert_eq!(
            non_translatable_shortcut("2026-11-19").as_deref(),
            Some("2026-11-19")
        );
        assert_eq!(
            non_translatable_shortcut("[[img0]]").as_deref(),
            Some("[[img0]]")
        );
        assert_eq!(
            non_translatable_shortcut("0x7F3A").as_deref(),
            Some("0x7F3A")
        );
        assert!(non_translatable_shortcut("DEBUG MENU").is_none());
    }

    #[test]
    fn amd_apu_hybrid_layer_split_and_q6k_echo_cleanup_work() {
        let mut settings = AppSettings::default();
        settings.hardware_acceleration = true;
        settings.hy_mt2_gpu_layers = -1;
        let hw = HardwareProfile {
            total_ram_mb: 16_384,
            available_ram_mb: 10_240,
            cpu_cores: 16,
            cpu_name: Some("AMD Ryzen 7 8840HS w/ Radeon 780M Graphics".into()),
            gpu_name: Some("AMD Radeon 780M Graphics".into()),
            dedicated_vram_mb: 2_048,
            shared_vram_mb: 7_800,
            is_amd_apu: true,
            npu_available: true,
            npu_name: Some("NPU Compute Accelerator Device".into()),
            vulkan_compiled: true,
            vulkan_available: true,
            active_backend: "vulkan-amd-apu".into(),
            compute_decision: String::new(),
            recommended_tier: "1.8b-q4_k_m".into(),
            recommended_model_id: DEFAULT_HY_MT2_MODEL_ID.into(),
            recommendation_reason: String::new(),
            gpu_vendor: "amd".into(),
            is_discrete_gpu: false,
            selected_gpu_device_index: Some(0),
            cuda_compiled: false,
            cuda_available: false,
            detected_gpus: vec!["AMD Radeon 780M Graphics (Vulkan, 2048 MiB, 내장)".into()],
        };

        let (layers_18b, label_18b) = resolve_optimal_gpu_layers(&settings, &hw, 1_133_080_448);
        assert_eq!(layers_18b, 99);
        assert!(label_18b.contains("amd-apu"));

        let (layers_3b, _) = resolve_optimal_gpu_layers(&settings, &hw, 2_068_790_016);
        assert_eq!(layers_3b, 99);

        let (layers_7b, label_7b) = resolve_optimal_gpu_layers(&settings, &hw, 4_624_648_896);
        assert!(
            (8..=24).contains(&layers_7b),
            "Unexpected 7B hybrid layers: {layers_7b}"
        );
        assert!(label_7b.contains("amd-hybrid"));

        let noisy = "[배경 정보]\n「こんにちは」 -> “안녕하세요.”\n[출처 텍스트]\n“오랜만이야.”";
        assert_eq!(clean_hy_mt2_output(noisy), "“오랜만이야.”");
        assert_eq!(silent_ellipsis_shortcut("「……」").as_deref(), Some("“……”"));
    }

    #[test]
    fn idle_unload_respects_active_jobs_and_timeout() {
        let dir = std::env::temp_dir().join(format!("hy-mt2-test-{}", now_epoch_ms()));
        let engine = HyMt2Engine::new(dir.clone());
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            assert!(!engine.unload_if_idle(60).await);
        });
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "requires downloaded Hy-MT2-1.8B-Q4_K_M.gguf in AppLocalData"]
    fn real_vulkan_gguf_inference_smoke() {
        let local_app = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .expect("LOCALAPPDATA env missing");
        let models_dir = local_app
            .join("com.appleout.transratebrowser")
            .join("models");
        let model_path = models_dir.join(DEFAULT_HY_MT2_MODEL_ID);
        if !model_path.is_file() {
            return;
        }
        let engine = HyMt2Engine::new(models_dir);
        let mut settings = AppSettings::default();
        settings.provider = crate::model::ProviderKind::HyMt2;
        settings.model = DEFAULT_HY_MT2_MODEL_ID.to_string();
        settings.target_language = "한국어".to_string();
        settings.style = "auto".to_string();
        let glossary = vec![crate::ai::GlossaryRule {
            source: "Nvidia".into(),
            aliases: Vec::new(),
            translation: "엔비디아".into(),
            alternatives: String::new(),
            do_not_translate: false,
            reading: String::new(),
        }];
        let context = PromptContext {
            target_language: "한국어",
            style: "auto",
            project_name: None,
            previous_context: None,
            glossary: &glossary,
        };
        let inputs = vec![
            SegmentInput {
                id: "seg-1".into(),
                text: "Nvidia develops GPUs for AI computing [[img0]].".into(),
            },
            SegmentInput {
                id: "seg-2".into(),
                text: "Modern servers run inference workloads at scale.".into(),
            },
        ];
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (results, _, _) = engine
                .translate_segments(
                    &settings,
                    &inputs,
                    &context,
                    Some("https://example.invalid/smoke"),
                    &[],
                    true,
                    CancellationToken::new(),
                    |_| {},
                )
                .await
                .expect("Hy-MT2 inference failed");
            assert_eq!(results.len(), 2);
            assert!(results[0].translation.contains("엔비디아"));
            assert!(!results[1].translation.contains("번역할 것"));
            let _ = engine.unload().await;
        });
    }

    #[test]
    #[ignore = "bench corpus runner via HYMT2_BENCH_CORPUS/HYMT2_BENCH_OUT"]
    fn run_wave_corpus_benchmark() {
        #[derive(serde::Deserialize)]
        struct BenchGlossary {
            source: String,
            #[serde(default)]
            aliases: Vec<String>,
            translation: String,
            #[serde(default)]
            dnt: bool,
        }
        #[derive(serde::Deserialize)]
        struct BenchCase {
            id: usize,
            genre: String,
            #[serde(default)]
            page_title: String,
            style: String,
            target_lang: String,
            text: String,
            #[serde(default)]
            glossary: Vec<BenchGlossary>,
        }

        let corpus_path = std::env::var("HYMT2_BENCH_CORPUS")
            .expect("HYMT2_BENCH_CORPUS env var required");
        let out_path = std::env::var("HYMT2_BENCH_OUT")
            .expect("HYMT2_BENCH_OUT env var required");
        let raw_json = fs::read_to_string(&corpus_path).expect("read corpus json");
        let cases: Vec<BenchCase> = serde_json::from_str(&raw_json).expect("parse corpus json");

        let local_app = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .expect("LOCALAPPDATA env missing");
        let models_dir = local_app
            .join("com.appleout.transratebrowser")
            .join("models");
        let engine = HyMt2Engine::new(models_dir);
        let mut settings = AppSettings::default();
        settings.provider = crate::model::ProviderKind::HyMt2;
        settings.model = DEFAULT_HY_MT2_MODEL_ID.to_string();

        let backend = engine.ensure_backend().expect("ensure_backend");
        let spec = engine
            .resolve_worker_model_spec(&settings)
            .expect("resolve_worker_model_spec");
        let mut model_params = LlamaModelParams::default().with_n_gpu_layers(spec.n_gpu_layers);
        if spec.n_gpu_layers > 0 {
            model_params = model_params.with_split_mode(LlamaSplitMode::None);
            if let Some(dev_idx) = spec.preferred_device_index
                && let Ok(pinned) = LlamaModelParams::default()
                    .with_n_gpu_layers(spec.n_gpu_layers)
                    .with_split_mode(LlamaSplitMode::None)
                    .with_devices(&[dev_idx])
            {
                model_params = pinned;
            }
        }
        let model = LlamaModel::load_from_file(&backend, &spec.file_path, &model_params)
            .expect("load model");
        let family = ModelFamily::detect(&model, &spec.model_id);
        let mut session = HyMt2Session::new(
            &backend,
            &model,
            family,
            spec.ctx_size,
            spec.threads,
            spec.n_gpu_layers,
        )
        .expect("create session");
        let chat_template = model.chat_template(None).ok();
        let tmpl_raw = model
            .meta_val_str("tokenizer.chat_template")
            .unwrap_or_default();
        let uses_hy_template = tmpl_raw.contains("hy_User") || tmpl_raw.contains("hy_Assistant");
        let cancel = CancellationToken::new();

        let mut report = String::new();
        let mut retried_count = 0usize;
        let mut lp_sum = 0.0f64;
        let mut w4_sum = 0.0f64;
        let mut total_ms = 0u128;

        for c in &cases {
            let topic = sanitize_page_title_context(&c.page_title);
            let rules: Vec<crate::ai::GlossaryRule> = c
                .glossary
                .iter()
                .map(|g| crate::ai::GlossaryRule {
                    source: g.source.clone(),
                    aliases: g.aliases.clone(),
                    translation: g.translation.clone(),
                    alternatives: String::new(),
                    do_not_translate: g.dnt,
                    reading: String::new(),
                })
                .collect();
            let mut history = Vec::new();
            let t0 = std::time::Instant::now();
            let (out, conf, retried) = translate_segment_sequential_with_metrics(
                &mut session,
                &model,
                uses_hy_template,
                chat_template.as_ref(),
                &c.text,
                &c.target_lang,
                &c.style,
                topic.as_deref(),
                &rules,
                &mut history,
                spec.ctx_size,
                &cancel,
            )
            .expect("segment translation failed");
            let elapsed_ms = t0.elapsed().as_millis();
            total_ms += elapsed_ms;
            if retried {
                retried_count += 1;
            }
            lp_sum += f64::from(conf.avg_logprob);
            w4_sum += f64::from(conf.min_win4_logprob);

            let header = format!(
                "=== [{:02}] {} (style={}, tgt={}, {}ms, topic={}, avg_lp={:.3}, min_w4={:.3}, toks={}, retried={}) ===",
                c.id,
                c.genre,
                c.style,
                c.target_lang,
                elapsed_ms,
                topic.as_deref().unwrap_or(""),
                conf.avg_logprob,
                conf.min_win4_logprob,
                conf.token_count,
                retried
            );
            report.push_str(&header);
            report.push('\n');
            report.push_str("SRC: ");
            report.push_str(&c.text);
            report.push('\n');
            report.push_str("OUT: ");
            report.push_str(&out);
            report.push_str("\n\n");
        }

        let n = cases.len().max(1) as f64;
        let summary = format!(
            "SUMMARY: cases={} retried={} mean_avg_lp={:.4} mean_min_w4={:.4} total_ms={}\n",
            cases.len(),
            retried_count,
            lp_sum / n,
            w4_sum / n,
            total_ms
        );
        report.push_str(&summary);
        fs::write(&out_path, &report).expect("write bench out");
        println!("{summary}");
    }

    #[test]
    fn universal_nvidia_amd_intel_cpu_selection_and_allocation_work() {
        let mut settings = AppSettings::default();
        settings.hardware_acceleration = true;
        settings.hy_mt2_gpu_layers = -1;

        // 1. Intel Core + Intel UHD iGPU + NVIDIA RTX 4060 Laptop GPU (Optimus dual-GPU, Vulkan & CUDA)
        let optimus_candidates = vec![
            GgmlDeviceCandidate {
                index: 0,
                name: "Vulkan0".into(),
                description: "Intel(R) UHD Graphics".into(),
                backend: "Vulkan".into(),
                is_discrete: false,
                memory_total_mb: 8_000,
            },
            GgmlDeviceCandidate {
                index: 1,
                name: "Vulkan1".into(),
                description: "NVIDIA GeForce RTX 4060 Laptop GPU".into(),
                backend: "Vulkan".into(),
                is_discrete: true,
                memory_total_mb: 8_188,
            },
        ];
        let picked_vk = select_best_ggml_gpu(&optimus_candidates).expect("must pick RTX 4060");
        assert_eq!(picked_vk.index, 1);
        assert_eq!(detect_gpu_vendor(&picked_vk.description, None), "nvidia");

        let mut optimus_with_cuda = optimus_candidates.clone();
        optimus_with_cuda.push(GgmlDeviceCandidate {
            index: 2,
            name: "CUDA0".into(),
            description: "NVIDIA GeForce RTX 4060 Laptop GPU".into(),
            backend: "CUDA".into(),
            is_discrete: true,
            memory_total_mb: 8_188,
        });
        let picked_cuda =
            select_best_ggml_gpu(&optimus_with_cuda).expect("must prefer CUDA over Vulkan");
        assert_eq!(picked_cuda.index, 2);

        let rtx_4060_hw = HardwareProfile {
            total_ram_mb: 16_384,
            available_ram_mb: 10_000,
            cpu_cores: 16,
            cpu_name: Some("13th Gen Intel(R) Core(TM) i7-13700H".into()),
            gpu_name: Some("NVIDIA GeForce RTX 4060 Laptop GPU".into()),
            dedicated_vram_mb: 8_188,
            shared_vram_mb: 8_192,
            is_amd_apu: false,
            npu_available: false,
            npu_name: None,
            vulkan_compiled: true,
            vulkan_available: true,
            active_backend: "vulkan-nvidia".into(),
            compute_decision: String::new(),
            recommended_tier: "7b-q4_k_m".into(),
            recommended_model_id: HY_MT2_HIGH_SPEC_MODEL_ID.into(),
            recommendation_reason: String::new(),
            gpu_vendor: "nvidia".into(),
            is_discrete_gpu: true,
            selected_gpu_device_index: Some(1),
            cuda_compiled: false,
            cuda_available: false,
            detected_gpus: vec![
                "Intel(R) UHD Graphics (Vulkan, 8000 MiB, 내장)".into(),
                "NVIDIA GeForce RTX 4060 Laptop GPU (Vulkan, 8188 MiB, 외장)".into(),
            ],
        };
        assert_eq!(
            resolve_optimal_gpu_layers(&settings, &rtx_4060_hw, 1_133_080_448),
            (99, "vulkan(nvidia-ngl=99)".to_string())
        );
        assert_eq!(
            resolve_optimal_gpu_layers(&settings, &rtx_4060_hw, 4_624_648_896),
            (99, "vulkan(nvidia-ngl=99)".to_string())
        );

        let mut rtx_4060_cuda_hw = rtx_4060_hw.clone();
        rtx_4060_cuda_hw.cuda_available = true;
        rtx_4060_cuda_hw.active_backend = "cuda-nvidia".into();
        assert_eq!(
            resolve_optimal_gpu_layers(&settings, &rtx_4060_cuda_hw, 4_624_648_896),
            (99, "cuda(nvidia-ngl=99)".to_string())
        );

        // 2. AMD Ryzen 7 + Radeon 780M iGPU + NVIDIA RTX 4070 dual-GPU laptop: RTX 4070 wins, NOT is_amd_apu!
        let dual_amd_nvidia = vec![
            GgmlDeviceCandidate {
                index: 0,
                name: "Vulkan0".into(),
                description: "AMD Radeon(TM) 780M Graphics".into(),
                backend: "Vulkan".into(),
                is_discrete: false,
                memory_total_mb: 2_048,
            },
            GgmlDeviceCandidate {
                index: 1,
                name: "Vulkan1".into(),
                description: "NVIDIA GeForce RTX 4070 Laptop GPU".into(),
                backend: "Vulkan".into(),
                is_discrete: true,
                memory_total_mb: 8_188,
            },
        ];
        let picked_dual =
            select_best_ggml_gpu(&dual_amd_nvidia).expect("must pick RTX 4070 over 780M");
        assert_eq!(picked_dual.index, 1);
        assert_eq!(detect_gpu_vendor(&picked_dual.description, None), "nvidia");

        // 3. AMD Ryzen 5 + NVIDIA GTX 1650 (4 GB VRAM): 1.8B full offload, 7B hybrid split (not amd-apu!)
        let gtx_1650_hw = HardwareProfile {
            total_ram_mb: 16_384,
            available_ram_mb: 10_000,
            cpu_cores: 12,
            cpu_name: Some("AMD Ryzen 5 5600X".into()),
            gpu_name: Some("NVIDIA GeForce GTX 1650".into()),
            dedicated_vram_mb: 4_096,
            shared_vram_mb: 8_192,
            is_amd_apu: false,
            npu_available: false,
            npu_name: None,
            vulkan_compiled: true,
            vulkan_available: true,
            active_backend: "vulkan-nvidia".into(),
            compute_decision: String::new(),
            recommended_tier: "1.8b-q4_k_m".into(),
            recommended_model_id: DEFAULT_HY_MT2_MODEL_ID.into(),
            recommendation_reason: String::new(),
            gpu_vendor: "nvidia".into(),
            is_discrete_gpu: true,
            selected_gpu_device_index: Some(0),
            cuda_compiled: false,
            cuda_available: false,
            detected_gpus: vec!["NVIDIA GeForce GTX 1650 (Vulkan, 4096 MiB, 외장)".into()],
        };
        assert_eq!(
            resolve_optimal_gpu_layers(&settings, &gtx_1650_hw, 1_133_080_448),
            (99, "vulkan(nvidia-ngl=99)".to_string())
        );
        let (gtx_7b_layers, gtx_7b_label) =
            resolve_optimal_gpu_layers(&settings, &gtx_1650_hw, 4_624_648_896);
        assert!(
            (8..33).contains(&gtx_7b_layers),
            "Unexpected 4GB GTX 1650 7B hybrid layers: {gtx_7b_layers}"
        );
        assert!(
            gtx_7b_label.contains("nvidia-hybrid"),
            "label={gtx_7b_label}"
        );
        assert!(!gtx_7b_label.contains("amd-"), "label={gtx_7b_label}");

        // 4. Intel Core + Intel Iris Xe iGPU only (128 MiB DXGI dedicated + 8192 MiB shared)
        let intel_igpu_hw = HardwareProfile {
            total_ram_mb: 16_384,
            available_ram_mb: 10_000,
            cpu_cores: 12,
            cpu_name: Some("12th Gen Intel(R) Core(TM) i5-1240P".into()),
            gpu_name: Some("Intel(R) Iris(R) Xe Graphics".into()),
            dedicated_vram_mb: 128,
            shared_vram_mb: 8_192,
            is_amd_apu: false,
            npu_available: false,
            npu_name: None,
            vulkan_compiled: true,
            vulkan_available: true,
            active_backend: "vulkan-intel-igpu".into(),
            compute_decision: String::new(),
            recommended_tier: "1.8b-q4_k_m".into(),
            recommended_model_id: DEFAULT_HY_MT2_MODEL_ID.into(),
            recommendation_reason: String::new(),
            gpu_vendor: "intel".into(),
            is_discrete_gpu: false,
            selected_gpu_device_index: Some(0),
            cuda_compiled: false,
            cuda_available: false,
            detected_gpus: vec!["Intel(R) Iris(R) Xe Graphics (Vulkan, 8192 MiB, 내장)".into()],
        };
        assert_eq!(
            resolve_optimal_gpu_layers(&settings, &intel_igpu_hw, 1_133_080_448),
            (99, "vulkan(intel-igpu-ngl=99)".to_string())
        );
        let (intel_7b_layers, intel_7b_label) =
            resolve_optimal_gpu_layers(&settings, &intel_igpu_hw, 4_624_648_896);
        assert!((8..33).contains(&intel_7b_layers));
        assert!(
            intel_7b_label.contains("intel-igpu-hybrid"),
            "label={intel_7b_label}"
        );

        // 5. Software renderers only & CPU-only PC fallback
        let sw_only = vec![
            GgmlDeviceCandidate {
                index: 0,
                name: "Vulkan0".into(),
                description: "Microsoft Basic Render Driver".into(),
                backend: "Vulkan".into(),
                is_discrete: false,
                memory_total_mb: 4_096,
            },
            GgmlDeviceCandidate {
                index: 1,
                name: "Vulkan1".into(),
                description: "llvmpipe (LLVM 17.0.6, 256 bits)".into(),
                backend: "Vulkan".into(),
                is_discrete: false,
                memory_total_mb: 4_096,
            },
        ];
        assert!(select_best_ggml_gpu(&sw_only).is_none());

        let cpu_only_hw = HardwareProfile {
            total_ram_mb: 8_192,
            available_ram_mb: 5_000,
            cpu_cores: 4,
            cpu_name: Some("Intel(R) Pentium(R) Gold G6400 CPU".into()),
            gpu_name: None,
            dedicated_vram_mb: 0,
            shared_vram_mb: 0,
            is_amd_apu: false,
            npu_available: false,
            npu_name: None,
            vulkan_compiled: true,
            vulkan_available: false,
            active_backend: "cpu".into(),
            compute_decision: String::new(),
            recommended_tier: "1.8b-q4_k_m".into(),
            recommended_model_id: DEFAULT_HY_MT2_MODEL_ID.into(),
            recommendation_reason: String::new(),
            gpu_vendor: "none".into(),
            is_discrete_gpu: false,
            selected_gpu_device_index: None,
            cuda_compiled: false,
            cuda_available: false,
            detected_gpus: Vec::new(),
        };
        assert_eq!(
            resolve_optimal_gpu_layers(&settings, &cpu_only_hw, 1_133_080_448),
            (0, "cpu(native)".to_string())
        );
    }

    #[test]
    fn option1_page_context_and_confidence_scoring_work() {
        assert_eq!(
            sanitize_page_title_context("Transformer (deep learning) - Wikipedia").as_deref(),
            Some("Transformer (deep learning)")
        );
        assert_eq!(
            sanitize_page_title_context("Transport Layer Security | MDN").as_deref(),
            Some("Transport Layer Security")
        );
        assert_eq!(sanitize_page_title_context("Fluo"), None);
        assert_eq!(sanitize_page_title_context("https://example.com/foo"), None);
        assert_eq!(sanitize_page_title_context("   "), None);

        let prompt_with_topic = format_single_prompt_ext_with_topic(
            "Attention weights determine how strongly each token attends to context.",
            "한국어",
            "auto",
            Some("Transformer (deep learning) - Wikipedia"),
            &[],
            &[],
            false,
        );
        assert!(prompt_with_topic.contains("[Background Information]\nTopic: Transformer (deep learning)"));
        assert!(prompt_with_topic.contains("considering the background information"));

        let zh_prompt_topic = format_single_prompt_ext_with_topic(
            "该模型在马尔可夫决策环境中不断优化策略网络的参数。",
            "한국어",
            "auto",
            Some("强化学习 - 维基百科"),
            &[],
            &[],
            false,
        );
        assert!(zh_prompt_topic.contains("[背景信息]\n主题：强化学习"));

        let zh_redundant_topic = format_single_prompt_ext_with_topic(
            "该模型在强化学习环境中不断优化策略网络的参数。",
            "한국어",
            "auto",
            Some("强化学习 - 维基百科"),
            &[],
            &[],
            false,
        );
        assert!(!zh_redundant_topic.contains("主题：强化学习"));

        let dialogue_prompt = format_single_prompt_ext_with_topic(
            "「本当にこれで助かったのか」",
            "한국어",
            "novel",
            Some("羅生門 (小説) - Wikipedia"),
            &[],
            &[],
            false,
        );
        assert!(!dialogue_prompt.contains("Topic:"));

        assert_eq!(
            clean_hy_mt2_output("Topic: Transformer (deep learning)\n어텐션 가중치가 결정된다."),
            "어텐션 가중치가 결정된다."
        );
        assert!(looks_like_prompt_echo(
            "Attention weights decide context.",
            "Topic: Transformer"
        ));

        let logits = [0.0f32, 3.0f32, -2.0f32];
        let lp_high = token_log_prob(&logits, llama_cpp_2::token::LlamaToken(1));
        let lp_low = token_log_prob(&logits, llama_cpp_2::token::LlamaToken(2));
        assert!(lp_high > -0.2 && lp_high < 0.0);
        assert!(lp_low < lp_high - 4.0);
        assert_eq!(token_log_prob(&logits, llama_cpp_2::token::LlamaToken(99)), 0.0);

        let mut ok_tracker = ConfidenceTracker::new();
        for _ in 0..12 {
            ok_tracker.push(-0.08);
        }
        assert!(!ok_tracker.summary().is_low_confidence(80));

        let mut bad_tracker = ConfidenceTracker::new();
        for lp in [
            -0.06, -0.07, -0.95, -1.05, -0.92, -0.88, -0.06, -0.08, -0.05, -0.07, -0.06, -0.08,
        ] {
            bad_tracker.push(lp);
        }
        assert!(bad_tracker.summary().is_low_confidence(80));

        assert!(has_unexpected_script_glitch(
            "Eukaryotes are organisms.",
            "진핵생물은 진핵생물域이다.",
            "Korean"
        ));
        assert!(has_unexpected_script_glitch(
            "PostgreSQL supports stored procedures.",
            "PostgreSQLはストOREDプロシージャに対応。",
            "Japanese"
        ));
        assert!(!has_unexpected_script_glitch(
            "PostgreSQL supports SQL and RDBMS features.",
            "PostgreSQLはSQL準拠のリレーショナルデータベース（RDBMS）です。",
            "Japanese"
        ));
    }

    #[test]
    fn wave4_strict_systemic_quality_guards_work() {
        let short_bullet_prompt = format_single_prompt_ext_with_topic(
            "- Stabilize never type",
            "한국어",
            "literal",
            Some("rust/RELEASES.md"),
            &[],
            &[],
            false,
        );
        assert!(short_bullet_prompt.contains("Topic: rust/RELEASES.md"));

        let unwrapped = unwrap_markdown_links_for_translation(
            "- [Lint against repeated #[repr(..)] attributes](https://github.com/rust-lang/rust/pull/1) and [[0|PCIe]]",
        );
        assert!(unwrapped.contains("Lint against repeated #[repr(..)] attributes"));
        assert!(unwrapped.contains("[[0|PCIe]]"));
        assert!(!unwrapped.contains("]("));

        let cleaned_echo = clean_hy_mt2_output(
            "[원본 텍스트]\n- 반복되는 #[repr(..)] 속성에 대한 린트를 추가했다.\n[원본 텍스트]",
        );
        assert_eq!(
            cleaned_echo,
            "- 반복되는 #[repr(..)] 속성에 대한 린트를 추가했다."
        );

        let glossary = vec![crate::ai::GlossaryRule {
            source: "CERN".to_string(),
            aliases: vec![],
            translation: "유럽입자물리연구소(CERN)".to_string(),
            alternatives: String::new(),
            do_not_translate: false,
            reading: String::new(),
        }];
        let pre = apply_glossary_pre_substitute("CERN (the lab) runs the LHC.", &glossary);
        assert!(!pre.contains("유럽입자물리연구소(유럽입자물리연구소"));
        let mut spaced_post = "유럽 입자물리연구소(CERN)는 LHC를 운영한다.".to_string();
        apply_glossary_post_enforce("CERN runs the LHC.", &mut spaced_post, &glossary);
        assert!(!spaced_post.contains("유럽입자물리연구소(유럽입자물리연구소"));

        let mut alt_paren_post = "이 장비는 유럽 핵공학 연구기구(CERN)가 건설했다.".to_string();
        apply_glossary_post_enforce(
            "It was built by the European Organization for Nuclear Research (CERN).",
            &mut alt_paren_post,
            &glossary,
        );
        assert_eq!(alt_paren_post, "이 장비는 유럽 핵공학 연구기구(CERN)가 건설했다.");

        assert!(has_korean_grammar_or_register_defect(
            "- Backports change\n- Stabilize never type",
            "- 변경 사항을 반영한다.\n- Stabilize는 절대 사용하지 마세요.",
            "Korean"
        ));

        let mut morph = "이 기술의 역사가 길습니다. 암세포를 표적으로 삼할 수 있다.".to_string();
        fix_korean_morphology_pure(&mut morph);
        normalize_korean_narration_endings(&mut morph);
        assert_eq!(
            morph,
            "이 기술의 역사가 길다. 암세포를 표적으로 삼을 수 있다."
        );

        assert!(!has_numeric_or_marker_loss(
            "Revenue reached 1.5 billion across 10,000 stores in 2026.",
            "2026년 1만 개 매장에서 매출이 15억에 도달했다."
        ));
        assert!(has_numeric_or_marker_loss(
            "In 2026 [[0|PCIe]] latency stayed low.",
            "지연 시간이 낮게 유지되었다."
        ));

        assert!(has_korean_grammar_or_register_defect(
            "CAR-T targets cancer cells.",
            "암세포를 표적으로 삼할 수 있다.",
            "Korean"
        ));
        assert!(has_korean_grammar_or_register_defect(
            "The history is long.",
            "역사가 길습니다.",
            "Korean"
        ));
        assert!(!has_korean_grammar_or_register_defect(
            "The history is long.",
            "역사가 길다.",
            "Korean"
        ));

        let long_src = "EUV lithography systems reflect extreme ultraviolet light off multilayer mirrors in vacuum.";
        assert!(has_repetition_or_truncation(long_src, "극자외선 노광", "Korean"));
        assert!(has_untranslated_prose_residue(
            "This treaty regulated industrial monopolies and trusts across interstate commerce.",
            "This treaty regulated industrial monopolies across 주간 상거래.",
            "Korean"
        ));

        let bad_conf = ConfidenceSummary {
            avg_logprob: -0.05,
            min_win4_logprob: -0.20,
            token_count: 14,
        };
        let clean_conf = ConfidenceSummary {
            avg_logprob: -0.14,
            min_win4_logprob: -0.55,
            token_count: 14,
        };
        let bad_text = "암세포를 표적으로 삼할 수 있다.";
        let bad_report = evaluate_translation_quality(
            "CAR-T targets cancer cells.",
            bad_text,
            "Korean",
            "literal",
        );
        assert!(bad_report.defect_count() > 0);
        assert!(should_prefer_retry_candidate_with_report(
            "CAR-T targets cancer cells.",
            "Korean",
            "literal",
            bad_text,
            bad_conf,
            bad_report,
            "암세포를 표적으로 삼을 수 있다.",
            clean_conf,
            false,
        ));
    }

    #[test]
    fn phase1_accuracy_and_critic_guards_work() {
        let two_sent = "First sentence explains extreme ultraviolet light. Second sentence focuses on multilayer mirror substrates.";
        let split_sdr = split_paragraph_sentences_for_refinement(two_sent).unwrap();
        assert_eq!(split_sdr.len(), 2);
        assert!(split_long_paragraph_sentences(two_sent).is_none());

        assert!(has_unexpected_script_glitch(
            "東京都港区港南（品川駅前）に本社を置く。",
            "도쿄 미나토구 고난(hinagawa 역 앞)에 본사가 있다.",
            "Korean"
        ));
        assert!(!has_unexpected_script_glitch(
            "PostgreSQL supports RDBMS workloads.",
            "PostgreSQL은 RDBMS 워크로드를 지원한다.",
            "Korean"
        ));

        assert!(has_repetition_or_truncation(
            "Sony headquarters is in Minato, Tokyo.",
            "본사는 도쿄 도쿄도 미나토구에 있다.",
            "Korean"
        ));

        assert!(has_korean_grammar_or_register_defect(
            "- Stabilize never type",
            "- Stabilize는 절대 사용하지 마세요.",
            "Korean"
        ));
        assert!(has_korean_grammar_or_register_defect(
            "CAR-T cells — also called receptors — target antigens.",
            "CAR-T 세포 – 수용체라고도 불리며 –는 항원을 표적으로 삼는다.",
            "Korean"
        ));

        let pre_dash = preprocess_source_text(
            "T cells —also known as receptors—are engineered proteins.",
            "Korean",
            "auto",
        );
        assert_eq!(
            pre_dash,
            "T cells — also known as receptors — are engineered proteins."
        );

        let mut quoted_narration = "이 개념은 “에이전트”라고 해요. 그는 “잘 있어요.”라고 했다.".to_string();
        normalize_korean_narration_endings(&mut quoted_narration);
        assert_eq!(
            quoted_narration,
            "이 개념은 “에이전트”라고 한다. 그는 “잘 있어요.”라고 했다."
        );
    }

    #[test]
    fn wave5_systemic_precision_guards_work() {
        let mut jo = "인공 신경망은 쉽게 말해 학습 기능을 갖는 것이죠. 항상 그렇죠.".to_string();
        normalize_korean_narration_endings(&mut jo);
        assert_eq!(
            jo,
            "인공 신경망은 쉽게 말해 학습 기능을 갖는 것이다. 항상 그렇죠."
        );

        assert!(has_unexpected_script_glitch(
            "日本国憲法（旧字体: 日本國憲法）",
            "일본국헌법(日本國憲法, 旧체: 日本國憲法)",
            "Korean"
        ));
        assert!(!has_unexpected_script_glitch(
            "日本国憲法（旧字体: 日本國憲法）",
            "일본국헌법(日本國憲法, 구자체: 日本國憲法)",
            "Korean"
        ));

        let stray_fixed = postprocess_translation_output(
            "The right entitles a person to delete data.",
            "Korean",
            "literal",
            "”잊힐 권리는 개인이 데이터를 삭제할 수 있게 한다.".to_string(),
        );
        assert_eq!(
            stray_fixed,
            "잊힐 권리는 개인이 데이터를 삭제할 수 있게 한다."
        );

        assert!(has_korean_grammar_or_register_defect(
            "Individuals want to \"determine their life\".",
            "개인들은 \"자신의 삶을 결정하고자 한다.",
            "Korean"
        ));
        assert!(!has_korean_grammar_or_register_defect(
            "Individuals want to \"determine their life\".",
            "개인들은 “자신의 삶을 결정”하고자 한다.",
            "Korean"
        ));

        let bullet_prompt = format_single_prompt(
            "- openssl: remove the common name fallback",
            "한국어",
            "auto",
            &[],
            &[],
        );
        assert!(bullet_prompt.contains("concise technical changelog note"));

        let clean_first_conf = ConfidenceSummary {
            avg_logprob: -0.098,
            min_win4_logprob: -0.60,
            token_count: 80,
        };
        let slightly_higher_halluc_conf = ConfidenceSummary {
            avg_logprob: -0.088,
            min_win4_logprob: -0.50,
            token_count: 80,
        };
        let clean_rep = evaluate_translation_quality(
            "Rust achieves memory safety without garbage collection.",
            "Rust는 가버지 컬렉션 없이 메모리 안전성을 달성한다.",
            "Korean",
            "auto",
        );
        assert!(!should_prefer_retry_candidate_with_report(
            "Rust achieves memory safety without garbage collection.",
            "Korean",
            "auto",
            "Rust는 가버지 컬렉션 없이 메모리 안전성을 달성한다.",
            clean_first_conf,
            clean_rep,
            "Rust는 버거 컬렉션 없이 메모리 안전성을 달성한다.",
            slightly_higher_halluc_conf,
            true,
        ));
    }

    #[test]
    fn wave6_systemic_refinements_work() {
        assert_eq!(
            preprocess_source_text(
                "日本銀行（にっぽんぎんこう、英: Bank of Japan）は",
                "Korean",
                "polished",
            ),
            "日本銀行（英: Bank of Japan）は"
        );
        assert_eq!(
            preprocess_source_text("新宿駅（しんじゅくえき）は", "Korean", "auto"),
            "新宿駅は"
        );
        assert_eq!(
            preprocess_source_text(
                "『銀河鉄道の夜』（銀河鐵道の夜、ぎんがてつどうのよる）は",
                "Korean",
                "novel",
            ),
            "『銀河鉄道の夜』（銀河鐵道の夜）は"
        );
        assert_eq!(
            preprocess_source_text("Rust（ラスト）は", "Korean", "auto"),
            "Rust（ラスト）は"
        );

        let mut adj = "더 깊은 신경망은 훈련하기가 더 어렵습니다. 매우 자연스럽습니다. 크기가 큽니다.".to_string();
        normalize_korean_narration_endings(&mut adj);
        assert_eq!(
            adj,
            "더 깊은 신경망은 훈련하기가 더 어렵다. 매우 자연스럽다. 크기가 크다."
        );

        let bullet_out = postprocess_translation_output(
            "- fs: add `File::set_times` ([#8504])",
            "Korean",
            "auto",
            "- fs: `File::set_times`를 추가하세요. ([#8504])".to_string(),
        );
        assert_eq!(
            bullet_out,
            "- fs: `File::set_times`를 추가한다. ([#8504])"
        );

        let user_instr = postprocess_translation_output(
            "- Please verify your settings carefully.",
            "Korean",
            "auto",
            "- 설정을 주의 깊게 확인하세요.".to_string(),
        );
        assert_eq!(user_instr, "- 설정을 주의 깊게 확인하세요.");
    }

    #[test]
    fn wave7_full_audit_systemic_precision_guards_work() {
        assert!(has_untranslated_prose_residue(
            "In cryptography, a zero-knowledge proof is a protocol.",
            "암호학에서, zero-knowledge proof란 프로토콜이다.",
            "Korean",
        ));
        assert!(!has_untranslated_prose_residue(
            "TSMC pioneered the pure-play foundry business model.",
            "TSMC는 ‘pure-play foundry’ 모델을 도입했다.",
            "Korean",
        ));
        assert!(!has_untranslated_prose_residue(
            "Artificial intelligence (AI) studies computer intelligence.",
            "인공지능(영어: artificial intelligence)은 분야다.",
            "Korean",
        ));

        assert_eq!(
            preprocess_source_text(
                "『坊つちやん』（新仮名: 坊っちゃん、ぼっちゃん）は、夏目漱石の小説。",
                "Korean",
                "novel",
            ),
            "『坊っちゃん』は、夏目漱石の小説。"
        );
        assert_eq!(
            preprocess_source_text("Rust（ラスト）は", "Korean", "auto"),
            "Rust（ラスト）は"
        );

        assert_eq!(
            preprocess_source_text(
                "- runtime: add `Builder::max_io_events_per_busy_tick` ([#8410])",
                "Korean",
                "auto",
            ),
            "add `Builder::max_io_events_per_busy_tick` ([#8410])"
        );
        assert_eq!(
            postprocess_translation_output(
                "- runtime: add `Builder::max_io_events_per_busy_tick` ([#8410])",
                "Korean",
                "auto",
                "`Builder::max_io_events_per_busy_tick`를 추가한다. ([#8410])".to_string(),
            ),
            "- runtime: `Builder::max_io_events_per_busy_tick`를 추가한다. ([#8410])"
        );
        assert_eq!(
            postprocess_translation_output(
                "- net: implement `Default` for `named_pipe::{ClientOptions, ServerOptions}` ([#8378])",
                "Korean",
                "auto",
                "`named_pipe::{ClientOptions, ServerOptions}`에 `Default`를 구현하기 ([#8378])"
                    .to_string(),
            ),
            "- net: `named_pipe::{ClientOptions, ServerOptions}`에 `Default`를 구현한다 ([#8378])"
        );

        let mut copula_and_verb =
            "또한 가장 많은 우주선이기도 한다. 하지만 작아 보이기도 한다.".to_string();
        normalize_korean_narration_endings(&mut copula_and_verb);
        assert_eq!(
            copula_and_verb,
            "또한 가장 많은 우주선이기도 하다. 하지만 작아 보이기도 한다."
        );

        let appos = postprocess_translation_output(
            "The Haber process, also called the Haber-Bosch process, is the main method.",
            "Korean",
            "natural",
            "하버-보쉬 공정, 즉 하버-보쉬 공정은 암모니아를 생산한다.".to_string(),
        );
        assert_eq!(appos, "하버-보쉬 공정은 암모니아를 생산한다.");

        let dict_verb = postprocess_translation_output(
            "The spelling NIPPON GINKO is also used.",
            "Korean",
            "polished",
            "일본어 발음을 표기한 ‘NIPPON GINKO’라고도 쓰다.".to_string(),
        );
        assert_eq!(
            dict_verb,
            "일본어 발음을 표기한 ‘NIPPON GINKO’라고도 쓰인다."
        );

        let passive_imnida = postprocess_translation_output(
            "It is an advantageous location and is seen from afar, and is also written as NIPPON GINKO.",
            "Korean",
            "polished",
            "유리한 위치입니다. 멀리 보입니다. ‘NIPPON GINKO’라고도 쓰입니다.".to_string(),
        );
        assert_eq!(
            passive_imnida,
            "유리한 위치다. 멀리 보인다. ‘NIPPON GINKO’라고도 쓰인다."
        );
    }

    #[test]
    fn wave7_mega_technical_guards_work() {
        // 1. Japanese & Traditional Chinese prompt/topic headers must be stripped & detected.
        assert_eq!(
            clean_hy_mt2_output("[背景情報]\nトピック：Redis – システム参考情報\nRedisはインメモリデータベースです。"),
            "Redisはインメモリデータベースです。"
        );
        assert!(looks_like_prompt_echo("Redis is fast.", "[背景情報]\nトピック：Redis\nRedisは速いです。"));
        assert!(looks_like_prompt_echo("Policy note", "[背景資訊]\n主題：隱私政策\n本政策說明..."));

        // 2. Markdown links inside parens avoid double parens `((...))`.
        assert_eq!(
            unwrap_markdown_links_for_translation(
                "- fix: resolve bug ([#15635](https://github.com/astral-sh/ruff/pull/15635))"
            ),
            "- fix: resolve bug (#15635: https://github.com/astral-sh/ruff/pull/15635)"
        );

        // 3. Mixed Hangul+Latin glitches (`메르크le`, `dot파일`) & untranslated short bullet lines (`bundle ViteTask client`).
        assert!(has_unexpected_script_glitch(
            "Merkle tree hashing",
            "메르크le 트리 해싱",
            "Korean"
        ));
        assert!(has_unexpected_script_glitch(
            "Do not store API tokens in dotfiles.",
            "dot파일에 API 토큰을 저장하지 마세요.",
            "Korean"
        ));
        assert!(!has_unexpected_script_glitch(
            "Please run git before push.",
            "푸시 전에 git을 실행해 주세요.",
            "Korean"
        ));
        assert!(has_untranslated_prose_residue(
            "* bundle ViteTask client (#22604)",
            "* bundle ViteTask client (#22604)",
            "Korean"
        ));

        // 4. Changelog URLs must not hide trailing polite/formal endings, and 1-syllable `-하기` (`피하기`, `통합하기`) normalizes.
        assert!(has_korean_grammar_or_register_defect(
            "- fix: catch errors in await block ([#19028](https://github.com/sveltejs/svelte/pull/19028))",
            "- fix: await 블록에서 오류를 잡습니다 (#19028 (https://github.com/sveltejs/svelte/pull/19028))",
            "Korean"
        ));
        assert!(has_korean_grammar_or_register_defect_with_style(
            "- Configuration files are loaded at startup.",
            "- 설정 파일은 시작 시 로드된다.",
            "Korean",
            "ui_polite"
        ));
        assert_eq!(
            postprocess_translation_output(
                "- Configuration files are loaded at startup.",
                "Korean",
                "ui_polite",
                "- 설정 파일은 시작 시 로드된다.".to_string(),
            ),
            "- 설정 파일은 시작 시 로드됩니다."
        );
        assert_eq!(
            postprocess_translation_output(
                "- [pylint] Avoid false positive ([#30466](https://github.com/astral-sh/ruff/pull/30466))",
                "Korean",
                "auto",
                "- [pylint] 잘못된 결과를 피하기 (#30466: https://github.com/astral-sh/ruff/pull/30466)".to_string(),
            ),
            "- [pylint] 잘못된 결과를 피한다 (#30466: https://github.com/astral-sh/ruff/pull/30466)"
        );
        assert_eq!(
            postprocess_translation_output(
                "- Unify hot reload (@sophiebits [#36962](https://github.com/react/react/pull/36962))",
                "Korean",
                "auto",
                "- 핫 리로드 통합하기 (@sophiebits #36962: https://github.com/react/react/pull/36962)".to_string(),
            ),
            "- 핫 리로드 통합한다 (@sophiebits #36962: https://github.com/react/react/pull/36962)"
        );

        // 5. Identifier/digit postpositions (`(AV1)는` -> `(AV1)은`, `DDR5은` -> `DDR5는`).
        assert_eq!(
            postprocess_translation_output(
                "AOMedia Video 1 (AV1) is a coding format.",
                "Korean",
                "auto",
                "AOMedia Video 1(AV1)는 코딩 형식이다.".to_string(),
            ),
            "AOMedia Video 1(AV1)은 코딩 형식이다."
        );
        assert_eq!(
            postprocess_translation_output(
                "DDR5 improves bandwidth.",
                "Korean",
                "auto",
                "DDR5은 대역폭을 높인다.".to_string(),
            ),
            "DDR5는 대역폭을 높인다."
        );
    }

    #[test]
    fn wave8_mega_web_ui_and_prose_guards_work() {
        // 1. Unbracketed Chinese/Korean background header leak cleanup & echo detection
        assert_eq!(
            clean_hy_mt2_output("背景信息：主题为太阳能发电。\n太阳能发电是将阳光转化为电能的过程。"),
            "太阳能发电是将阳光转化为电能的过程。"
        );
        assert!(looks_like_prompt_echo("Solar power converts sunlight.", "背景信息：主题为太阳能发电。\n太阳能发电..."));

        // 2. Japanese katakana middle dot `・` bullets split cleanly, normalize to `·`, and avoid false KANA_IN_KO
        let ja_list = "・アップデートの完了まで電源を切らないでください。\n・設定は同期されます。";
        assert!(segment_needs_line_split(ja_list));
        assert_eq!(
            postprocess_translation_output(
                "・アップデートの完了まで電源を切らないでください。",
                "Korean",
                "ui_polite",
                "・업데이트 완료까지 전원을 끄지 마세요.".to_string(),
            ),
            "· 업데이트 완료까지 전원을 끄지 마세요."
        );
        assert!(!has_unexpected_script_glitch("5つ星中4.7・更新", "5성 중 4.7점·업데이트됨", "Korean"));

        // 3. Unconditional Hangul+lowercase ASCII glitch catch (`오픈wheel` even when `wheel` is in source)
        assert!(has_unexpected_script_glitch(
            "Formula One racing for open-wheel cars.",
            "포뮬러 원은 오픈wheel 레이싱카 대회다.",
            "Korean"
        ));

        // 4. Short Web UI/CTA register harmonization (`-다` + `-세요` -> consistent polite `-습니다` + `-세요`)
        assert_eq!(
            postprocess_translation_output(
                "Only 3 left in stock — Add to Cart or Save for Later.",
                "Korean",
                "auto",
                "재고가 3개 남았다 — 장바구니에 추가하거나 나중에 저장하세요.".to_string(),
            ),
            "재고가 3개 남았습니다 — 장바구니에 추가하거나 나중에 저장하세요."
        );
        assert_eq!(
            postprocess_translation_output(
                "Hi! We're excited you're contributing to Vite! Before submitting, please read this guide.",
                "Korean",
                "natural",
                "안녕하세요! Vite에 기여하고자 하는 마음이 정말 기쁘다. 제출 전에 다음 가이드를 읽어보세요.".to_string(),
            ),
            "안녕하세요! Vite에 기여하고자 하는 마음이 정말 기쁩니다. 제출 전에 다음 가이드를 읽어보세요."
        );
        assert_eq!(
            postprocess_translation_output(
                "No matching results found. Try fewer filters or check your spelling.",
                "Korean",
                "auto",
                "검색 결과를 찾을 수 없습니다. 필터를 줄이거나 철자를 확인해 보세요.".to_string(),
            ),
            "검색 결과를 찾을 수 없습니다. 필터를 줄이거나 철자를 확인해 보세요."
        );
        assert!(!has_korean_grammar_or_register_defect_with_style(
            "No matching results found. Try fewer filters or check your spelling.",
            "검색 결과를 찾을 수 없습니다. 필터를 줄이거나 철자를 확인해 보세요.",
            "Korean",
            "auto"
        ));

        // 5. Inverted rating scale (`4.8 out of 5 stars` -> `5점 만점에 4.8점`) & adjective stem `불균형한다`
        assert_eq!(
            postprocess_translation_output(
                "4.8 out of 5 stars based on 1,420 reviews",
                "Korean",
                "auto",
                "4.8점 만점에 5점, 1,420건의 리뷰 기준".to_string(),
            ),
            "5점 만점에 4.8점, 1,420건의 리뷰 기준"
        );
        assert_eq!(
            postprocess_translation_output(
                "Population distribution is uneven.",
                "Korean",
                "natural",
                "인구 분포가 불균형한다.".to_string(),
            ),
            "인구 분포가 불균형하다."
        );

        // 6. Redundant `(English: ...)` removal in KO->EN while keeping `(DB)`
        assert_eq!(
            postprocess_translation_output(
                "경복궁(景福宮, 영어: Gyeongbokgung Palace)은 조선 왕조의 법궁이다.",
                "English",
                "natural",
                "Gyeongbokgung Palace (English: Gyeongbokgung Palace) is the main royal palace.".to_string(),
            ),
            "Gyeongbokgung Palace is the main royal palace."
        );
        assert_eq!(
            postprocess_translation_output(
                "데이터베이스(영어: database, DB)는 집합이다.",
                "English",
                "natural",
                "A database (English: database, DB) is a collection.".to_string(),
            ),
            "A database (DB) is a collection."
        );

        // 7. Wave 7 residual changelog `피하기 (`PLR1733`) (#30466)` & `잡습니다 (#19028)` normalization
        assert_eq!(
            postprocess_translation_output(
                "- [`pylint`] Avoid false positive (`PLR1733`) ([#30466](https://github.com/astral-sh/ruff/pull/30466))",
                "Korean",
                "auto",
                "- [`pylint`] 잘못된 결과를 피하기 (`PLR1733`) (#30466: https://github.com/astral-sh/ruff/pull/30466)".to_string(),
            ),
            "- [`pylint`] 잘못된 결과를 피한다 (`PLR1733`) (#30466: https://github.com/astral-sh/ruff/pull/30466)"
        );
        assert_eq!(
            postprocess_translation_output(
                "- fix: catch errors ([#19028](https://github.com/sveltejs/svelte/pull/19028))",
                "Korean",
                "auto",
                "- fix: 오류를 잡습니다 (#19028: https://github.com/sveltejs/svelte/pull/19028)".to_string(),
            ),
            "- fix: 오류를 잡는다 (#19028: https://github.com/sveltejs/svelte/pull/19028)"
        );
    }

    #[test]
    fn wave9_mega_academic_legal_guards_work() {
        assert!(has_unexpected_script_glitch(
            "Atomic nucleus splits into two nuclei.",
            "핵원자로 나\u{FFFD}는 현상을 말한다.",
            "Korean"
        ));

        assert_eq!(
            preprocess_source_text(
                "Catalysis (, kə-TAL-iss-iss) speeds up reactions via a catalyst ( KAT-əl-ist).",
                "Korean",
                "auto"
            ),
            "Catalysis speeds up reactions via a catalyst."
        );
        assert_eq!(
            preprocess_source_text(
                "Keynesian economics ( KAYN-zee-ən; sometimes Keynesianism) studies demand.",
                "Korean",
                "natural"
            ),
            "Keynesian economics (sometimes Keynesianism) studies demand."
        );
        assert_eq!(
            preprocess_source_text(
                "The Odyssey (, ODD-iss-ee; Ancient Greek: Ὀδύσσεια) is an epic.",
                "Japanese",
                "novel"
            ),
            "The Odyssey (Ancient Greek: Ὀδύσσεια) is an epic."
        );

        let mit_caps = "THE SOFTWARE IS PROVIDED \"AS IS\", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO MERCHANTABILITY.";
        let mit_norm = preprocess_source_text(mit_caps, "Korean", "literal");
        assert!(mit_norm.starts_with("The software is provided"));
        assert!(!mit_norm.contains("WARRANTY OF ANY KIND"));

        assert_eq!(
            postprocess_translation_output(
                "Each Contributor hereby grants You a license.",
                "Korean",
                "literal",
                "각 기여자는 본으로 당신에게 라이선스를 부여한다.".to_string(),
            ),
            "각 기여자는 이로써 당신에게 라이선스를 부여한다."
        );
        assert_eq!(
            postprocess_translation_output(
                "Learning from text leverages supervision.",
                "Korean",
                "auto",
                "원시 텍스트로부터의 학습은 지시 정보을 활용할 수 있다.".to_string(),
            ),
            "원시 텍스트로부터의 학습은 지시 정보를 활용할 수 있다."
        );
    }

    #[test]
    fn wave10_mega_literature_adversarial_guards_work() {
        assert_eq!(
            normalize_target_language_for_hy_mt2("Chinese (Traditional)"),
            "Traditional Chinese"
        );
        assert_eq!(
            normalize_target_language_for_hy_mt2("Traditional Chinese"),
            "Traditional Chinese"
        );
        assert_eq!(
            normalize_target_language_for_hy_mt2("Chinese (Simplified)"),
            "Chinese"
        );

        let na = "나".as_bytes();
        let neun = "는".as_bytes();
        assert!(!piece_produces_utf8_error(&[], na));
        assert!(piece_produces_utf8_error(&[], &[0x80]));
        assert!(!piece_produces_utf8_error(&[], &[0xEB]));
        assert!(piece_produces_utf8_error(&[0xEB], neun));
        let mut pending = Vec::new();
        update_pending_utf8(&mut pending, &[0xEB]);
        assert_eq!(pending, vec![0xEB]);
        update_pending_utf8(&mut pending, &[0x82, 0x98]);
        assert!(pending.is_empty());

        let dracula = postprocess_translation_output(
            "The dinner was good. (Mem., get recipe for Mina.)",
            "Korean",
            "novel",
            "저녁 식사는 레드페퍼를 넣어서 요리된 것이었어요. (기록: 미나의 레시피를 얻고 싶어요.)"
                .to_string(),
        );
        assert_eq!(
            dracula,
            "저녁 식사는 레드페퍼를 넣어서 요리된 것이었다. (기록: 미나의 레시피를 얻고 싶다.)"
        );

        let kokoro = postprocess_translation_output(
            "It felt natural to want to call him Sensei.",
            "Korean",
            "novel",
            "저에게는 그게 더 자연스러기 때문이다. 바로 “선생님”이라고 말하고 싶습니다."
                .to_string(),
        );
        assert_eq!(
            kokoro,
            "저에게는 그게 더 자연스럽기 때문이다. 바로 “선생님”이라고 말하고 싶다."
        );

        let noh_particles = postprocess_translation_output(
            "Performers are divided into roles such as shite and waki.",
            "Korean",
            "natural",
            "출연자들은 시테, 와키 등의 역할으로 나뉘며 부스러기만 남았다.".to_string(),
        );
        assert_eq!(
            noh_particles,
            "출연자들은 시테, 와키 등의 역할로 나뉘며 부스러기만 남았다."
        );

        let outer_quote_prose = postprocess_translation_output(
            "Call me Ishmael. Some years ago, having little money, I thought I would sail about. It is a way I have.",
            "Korean",
            "novel",
            "“이스마엘이라고 불러주세요. 몇 년 전에는 중요하지 않아요. 돈도 없었어요. 그렇게 생각했죠. 이건 방법이에요.”"
                .to_string(),
        );
        assert_eq!(
            outer_quote_prose,
            "이스마엘이라고 불러 달라. 몇 년 전에는 중요하지 않다. 돈도 없었다. 그렇게 생각했다. 이건 방법이다."
        );

        let ukiyoe_ja = postprocess_translation_output(
            "Ukiyo-e (Japanese: 浮世絵) is a genre of Japanese art.",
            "Japanese",
            "natural",
            "浮世絵（日本語：浮世絵）は、日本の芸術の一種です。".to_string(),
        );
        assert_eq!(ukiyoe_ja, "浮世絵は、日本の芸術の一種です。");

        // Wave 7 residual changelog `~지 마세요` -> `~지 않는다` (while preserving non-changelog prohibitions)
        assert_eq!(
            postprocess_translation_output(
                "- fix: don't keep a stale value ([#19426](https://github.com/sveltejs/svelte/pull/19426))",
                "Korean",
                "auto",
                "- 오래된 값을 유지하지 마세요 (#19426)".to_string(),
            ),
            "- fix: 오래된 값을 유지하지 않는다 (#19426)"
        );
        assert_eq!(
            postprocess_translation_output(
                "Please don't close the window.",
                "Korean",
                "ui_polite",
                "창을 닫지 마세요.".to_string(),
            ),
            "창을 닫지 마세요."
        );
        assert!(output_tail_forms_ko_latin_hybrid("일반적으로 메르크", "le"));
        assert!(!output_tail_forms_ko_latin_hybrid("일반적으로 `node", "js`"));
    }

    #[test]
    fn wave11_to_14_systemic_precision_guards_work() {
        // 1. Source arrows `→` / `->` preserved when source contains arrows, while genuine history echoes are still stripped.
        assert_eq!(
            clean_hy_mt2_output_for_source(
                "Where: `POST /admin/edit/{id}` → body field",
                "위치: `POST /admin/edit/{id}` → 본문 필드"
            ),
            "위치: `POST /admin/edit/{id}` → 본문 필드"
        );
        assert_eq!(
            clean_hy_mt2_output_for_source(
                "Overall reaction 6 CO₂ + 6 H₂O → C₆H₁₂O₆ + 6 O₂.",
                "전체 반응은 6 CO₂ + 6 H₂O → C₆H₁₂O₆ + 6 O₂이다."
            ),
            "전체 반응은 6 CO₂ + 6 H₂O → C₆H₁₂O₆ + 6 O₂이다."
        );
        assert_eq!(
            clean_hy_mt2_output_for_source(
                "Hello world.",
                "[배경 정보]\nfoo -> bar\n안녕하세요 세계."
            ),
            "안녕하세요 세계."
        );
        // Dynamic meta-header `[...에 대한 설명]` stripped when body remains.
        assert_eq!(
            clean_hy_mt2_output_for_source(
                "eBPF runs in the kernel.",
                "[eBPF에 대한 설명]\neBPF는 커널에서 실행된다."
            ),
            "eBPF는 커널에서 실행된다."
        );

        // 2. Bold changelog scopes and `- ` list bullet re-attachment (`W11[03]`).
        assert_eq!(
            preprocess_source_text("- **compiler-sfc:** honour user `onWarn`", "Korean", "auto"),
            "honour user `onWarn`"
        );
        assert_eq!(
            postprocess_translation_output(
                "- **compiler-sfc:** honour user `onWarn`",
                "Korean",
                "auto",
                "사용자 `onWarn`을 지원한다".to_string(),
            ),
            "- **compiler-sfc:** 사용자 `onWarn`을 지원한다"
        );
        assert_eq!(
            postprocess_translation_output(
                "- **compiler-dom:** plain item",
                "Korean",
                "auto",
                "**일반 항목**을 처리한다".to_string(),
            ),
            "- **compiler-dom:** **일반 항목**을 처리한다"
        );

        // 3. Backticked code copula `입니다` -> `이다` (`W11[13]`), inline citations before periods (`W11[20]`, `W13[09]`),
        //    changelog `-하기 (GH-119173).` (`W11[06]`), unambiguous verb lemmas (`W11[09]`, `W11[15]`), & honorific stack (`W14[01]`).
        assert_eq!(
            postprocess_translation_output(
                "The components are `Measurement` and `Meter`.",
                "Korean",
                "natural",
                "주요 구성 요소는 `Measurement`와 `Meter`입니다.".to_string(),
            ),
            "주요 구성 요소는 `Measurement`와 `Meter`이다."
        );
        assert_eq!(
            postprocess_translation_output(
                "It emerged as a solution [DoubleRatchet]. Recent trials showed high efficiency [1][2].",
                "Korean",
                "literal",
                "해결책으로 등장했습니다[DoubleRatchet]. 최근 시험은 높은 효율성을 보였습니다[1][2]."
                    .to_string(),
            ),
            "해결책으로 등장했다[DoubleRatchet]. 최근 시험은 높은 효율성을 보였다[1][2]."
        );
        assert_eq!(
            postprocess_translation_output(
                "- Fix `TileSet` preview icons in paint mode (GH-119173).",
                "Korean",
                "natural",
                "- 페인팅 모드에서 `TileSet` 미리보기 아이콘을 수정하기 (GH-119173).".to_string(),
            ),
            "- 페인팅 모드에서 `TileSet` 미리보기 아이콘을 수정한다 (GH-119173)."
        );
        let lemma_out = postprocess_translation_output(
            "It accepts `.htaccess` files. Batching writes reduces latency.",
            "Korean",
            "auto",
            "이 기능은 `.htaccess` 파일을 받아들이다. 지연 시간을 줄이다. 이것은 첫 줄이다."
                .to_string(),
        );
        assert_eq!(
            lemma_out,
            "이 기능은 `.htaccess` 파일을 받아들인다. 지연 시간을 줄인다. 이것은 첫 줄이다."
        );
        assert_eq!(
            postprocess_translation_output(
                "\"My dear Mr. Bennet,\" she said.",
                "Korean",
                "novel",
                "“친애하는 벤넷 씨님,” 그녀가 말했다.".to_string(),
            ),
            "“친애하는 벤넷 씨,” 그녀가 말했다."
        );
        assert_eq!(
            postprocess_translation_output(
                "It felt as though a ghost were inside.",
                "Korean",
                "novel",
                "마치 생각 속에 귀신이 있는 것처럼요.".to_string(),
            ),
            "마치 생각 속에 귀신이 있는 것처럼 말이다."
        );

        // 4. Tech/OS/Acronym Korean particles (`PostgreSQL는`->`은`, `macOS과`->`와`).
        assert_eq!(
            postprocess_translation_output(
                "PostgreSQL and macOS run reliably.",
                "Korean",
                "auto",
                "PostgreSQL는 macOS과 함께 안정적으로 동작한다.".to_string(),
            ),
            "PostgreSQL은 macOS와 함께 안정적으로 동작한다."
        );

        // 5. Multi-sentence UI polite consistency (`W12[06]`, `W12[26]`, `W12[28]`) & ALL-CAPS acronym (`W12[15]`).
        assert_eq!(
            postprocess_translation_output(
                "Are you sure you want to delete this field? This action cannot be undone.",
                "Korean",
                "auto",
                "이 필드를 삭제하시겠습니까? 이 작업은 되돌릴 수 없다.".to_string(),
            ),
            "이 필드를 삭제하시겠습니까? 이 작업은 되돌릴 수 없습니다."
        );
        assert_eq!(
            postprocess_translation_output(
                "A new sign-in was detected.\nPlease do not share your code.\nReset recovery keys if needed.",
                "Korean",
                "auto",
                "새 로그인이 감지되었다.\n코드를 공유하지 마세요.\n필요시 복구 키를 재설정하세요.".to_string(),
            ),
            "새 로그인이 감지되었습니다.\n코드를 공유하지 마세요.\n필요시 복구 키를 재설정하세요."
        );
        let norm_psf = normalize_all_caps_legal_prose(
            "5. PSF SHALL NOT BE LIABLE TO LICENSEE OR ANY OTHER USERS OF THIS SOFTWARE FOR ANY DAMAGES OR LOSS, EVEN IF ADVISED OF THE POSSIBILITY THEREOF.",
        );
        assert!(norm_psf.starts_with("5. PSF shall not be liable"), "{norm_psf}");

        // 6. Repetition, bare multi-char Hanzi outside parens in KO, Hangul in EN, and synthetic DNT recovery.
        assert!(has_repetition_or_truncation(
            "\"One.\" I answered. \"Two.\"",
            "“하나.” 내가 말했다.\n“둘!” 내가 대답했다.\n“둘!” 내가 대답했다.",
            "Korean"
        ));
        assert!(has_unexpected_script_glitch(
            "《聊齋誌異》是小說。",
            "《聊齋志異》는 소설이다.",
            "Korean"
        ));
        assert!(!has_unexpected_script_glitch(
            "훈민정음(訓民正音)은 문자다.",
            "요재지이(聊齋志異)는 소설이다.",
            "Korean"
        ));
        assert!(has_unexpected_script_glitch(
            "이순신(1545년~1598년)",
            "Yi Sun-sin (1545년 - 1598년)",
            "English"
        ));
        let mut dnt_out = "《엘든 링》은 `프로스프로덕션`이 개발한 게임이다.".to_string();
        apply_glossary_post_enforce(
            "Elden Ring is a game developed by FromSoftware.",
            &mut dnt_out,
            &[crate::ai::GlossaryRule {
                source: "FromSoftware".into(),
                aliases: vec![],
                translation: "FromSoftware".into(),
                alternatives: String::new(),
                do_not_translate: true,
                reading: String::new(),
            }],
        );
        assert_eq!(dnt_out, "《엘든 링》은 FromSoftware가 개발한 게임이다.");

        // 7. Fix A (multi-line UI polite alignment), Fix B (history echo detection), Fix C (CLI synopsis passthrough).
        let email_line1 = postprocess_translation_output(
            "A new sign-in to your cloud workspace was detected from Seoul, KR at 14:22 UTC.",
            "Korean",
            "ui_polite",
            "14:22 UTC에 서울, KR에서 클라우드 작업 공간에 새로운 로그인이 감지되었다.".to_string(),
        );
        assert_eq!(
            email_line1,
            "14:22 UTC에 서울, KR에서 클라우드 작업 공간에 새로운 로그인이 감지되었습니다."
        );
        let baggage_line1 = postprocess_translation_output(
            "1. Online check-in opens 24 hours before scheduled departure and closes 60 minutes prior to boarding.",
            "Korean",
            "ui_polite",
            "1. 온라인 체크인은 예정된 출발 24시간 전에 시작되며, 탑승 60분 전에 종료된다.".to_string(),
        );
        assert_eq!(
            baggage_line1,
            "1. 온라인 체크인은 예정된 출발 24시간 전에 시작되며, 탑승 60분 전에 종료됩니다."
        );

        let hist = vec![
            ContextPair {
                source: "\"Wedlock suits you,\" he remarked. \"I think, Watson, that you have put on seven and a half pounds since I saw you.\"".into(),
                translation: Some("“웨들록이 당신에게 잘 맞는 것 같아요,” 그가 말했다. “워센트, 내가 당신을 본 이후로 당신의 몸무게가 7.5파운드나 늘었다고 생각해요.”".into()),
            },
            ContextPair {
                source: "\"Seven!\" I answered.".into(),
                translation: Some("“7!” 내가 대답했다.".into()),
            },
        ];
        assert!(has_history_echo_in_translation(
            "\"Indeed, I should have thought a little more. Just a trifle more, I fancy, Watson.\"",
            "“정말이지, 좀 더 생각해봤어야 했는데. 워센트, 내가 당신을 본 이후로 당신의 몸무게가 7.5파운드나 늘었다고 생각해요.”\n“7!” 내가 대답했다.",
            &hist,
        ));
        assert!(!has_history_echo_in_translation(
            "\"Indeed, I should have thought a little more. Just a trifle more, I fancy, Watson.\"",
            "“정말이지, 조금 더 늘었을 거라 생각했는데. 조금 더 말일세, 왓슨.”",
            &hist,
        ));
        assert!(!has_history_echo_in_translation(
            "\"Seven!\" I answered.",
            "“7!” 내가 대답했다.",
            &hist,
        ));

        let cli_syn = "SYNOPSIS -------- [synopsis] git worktree add [-f] [--detach] [--checkout] [--lock [--reason <string>]] [--orphan] [(-b | -B) <new-branch>] <path> [<commit-ish>] git worktree list [-v | --porcelain [-z]] git worktree lock [--reason <string>] <worktree>";
        assert_eq!(
            non_translatable_shortcut(cli_syn).as_deref(),
            Some(cli_syn)
        );
        assert!(non_translatable_shortcut(
            "Use git worktree add [-f] [--detach] <path> to create a new working tree, or run git worktree prune [-n] [-v] [--expire <expire>] to clean up."
        ).is_none());
    }

    #[test]
    fn test_model_family_detection() {
        assert_eq!(
            ModelFamily::detect_from_meta("hunyuan-dense", "Hy-MT3-1.8B-Q4_K_M.gguf", ""),
            ModelFamily::HyMt3
        );
        assert_eq!(
            ModelFamily::detect_from_meta("hunyuan-dense", "Hy-MT2-1.8B-Q4_K_M.gguf", ""),
            ModelFamily::HyMt2
        );
        assert_eq!(
            ModelFamily::detect_from_meta("qwen35", "Qwen3.5-2B-Q4_K_M.gguf", ""),
            ModelFamily::Qwen35
        );
        assert_eq!(
            ModelFamily::detect_from_meta("qwen35moe", "custom.gguf", ""),
            ModelFamily::Qwen35
        );
        assert_eq!(
            ModelFamily::detect_from_meta("gemma4", "gemma-4-E2B-it-Q4_K_M.gguf", ""),
            ModelFamily::Gemma4
        );
        assert_eq!(
            ModelFamily::detect_from_meta("", "custom.gguf", "<|turn>user\n"),
            ModelFamily::Gemma4
        );
        assert_eq!(
            ModelFamily::detect_from_meta("", "custom.gguf", "<|im_start|>user\n"),
            ModelFamily::Qwen35
        );
        assert_eq!(
            ModelFamily::detect_from_meta("", "Hy-MT3-7B", "<｜hy_User｜>"),
            ModelFamily::HyMt3
        );
        assert!(!ModelFamily::Qwen35.capabilities().supports_kv_q8);
        assert!(ModelFamily::Qwen35.capabilities().prefer_clean_context_per_request);
        assert!(ModelFamily::Gemma4.capabilities().supports_kv_q8);
        assert!(ModelFamily::HyMt3.capabilities().supports_flash_attn);
    }

    #[test]
    fn test_family_prompt_builders() {
        let src = "See [[0|the docs]] and [[img0]] for details on Fluo Engine.";
        let glossary = vec![
            crate::ai::GlossaryRule {
                source: "Fluo Engine".into(),
                aliases: Vec::new(),
                translation: "Fluo Engine".into(),
                alternatives: String::new(),
                do_not_translate: true,
                reading: String::new(),
            },
            crate::ai::GlossaryRule {
                source: "docs".into(),
                aliases: Vec::new(),
                translation: "문서".into(),
                alternatives: String::new(),
                do_not_translate: false,
                reading: String::new(),
            },
        ];
        let history = vec![ContextPair {
            source: "Open the settings menu first to review your active options.".into(),
            translation: Some("먼저 설정 메뉴를 열어 활성 옵션을 확인하세요.".into()),
        }];

        let (hy_prompt, hy_bos) = format_family_prompt(
            ModelFamily::HyMt3,
            src,
            "Korean",
            "auto",
            Some("Fluo Browser Guide"),
            &glossary,
            &history,
            false,
        );
        assert!(!hy_bos);
        assert!(hy_prompt.starts_with("<｜hy_begin▁of▁sentence｜><｜hy_User｜>"));
        assert!(hy_prompt.ends_with("<｜hy_Assistant｜>"));
        assert!(hy_prompt.contains("[[0|the docs]]"));
        assert!(hy_prompt.contains("[[img0]]"));
        assert!(hy_prompt.contains("Topic: Fluo Browser Guide"));
        assert!(hy_prompt.contains("[Background Information]"));
        assert!(hy_prompt.contains("Fluo Engine"));

        let (qwen_prompt, qwen_bos) = format_family_prompt(
            ModelFamily::Qwen35,
            src,
            "Korean",
            "auto",
            Some("Fluo Browser Guide"),
            &glossary,
            &history,
            false,
        );
        assert!(!qwen_bos);
        assert!(qwen_prompt.starts_with("<|im_start|>system\n"));
        assert!(qwen_prompt.contains("Output ONLY the translated text"));
        assert!(qwen_prompt.contains("<context>"));
        assert!(qwen_prompt.contains("<source>\n"));
        assert!(!qwen_prompt.contains("[Background Information]"));
        assert!(!qwen_prompt.contains("[Source Text]"));
        assert!(qwen_prompt.contains("[[0|the docs]]"));
        assert!(qwen_prompt.contains("[[img0]]"));
        assert!(qwen_prompt.contains("<topic note="));
        assert!(qwen_prompt.contains("Fluo Engine"));
        assert!(qwen_prompt.ends_with("<|im_start|>assistant\n<think>\n\n</think>\n"));

        let (gemma_prompt, gemma_bos) = format_family_prompt(
            ModelFamily::Gemma4,
            src,
            "Korean",
            "auto",
            Some("Fluo Browser Guide"),
            &glossary,
            &history,
            false,
        );
        assert!(gemma_bos);
        assert!(gemma_prompt.starts_with("<|turn>system\n"));
        assert!(gemma_prompt.contains("Keep dialogue speech register"));
        assert!(gemma_prompt.contains("Keep character names and proper nouns consistent"));
        assert!(gemma_prompt.contains("<|turn>user\n"));
        assert!(gemma_prompt.contains("[[0|the docs]]"));
        assert!(gemma_prompt.contains("[[img0]]"));
        assert!(gemma_prompt.contains("Topic: Fluo Browser Guide"));
        assert!(gemma_prompt.contains("genre/context hint only"));
        assert!(gemma_prompt.contains("[Background Information]"));
        assert!(gemma_prompt.contains("Fluo Engine"));
        assert!(gemma_prompt.ends_with("<|turn>model\n"));
    }

    #[test]
    fn test_step1_cache_pollution_and_line_mismatch_guards() {
        let h = crate::text::sha256_hex("hello");
        let k1 = crate::text::cache_key_v2(
            &h,
            "llama-cpp",
            "Hy-MT3-1.8B-Q4_K_M.gguf",
            crate::ai::PROMPT_VERSION,
            "en",
            "ko",
            "auto",
            "g1",
        );
        let k2 = crate::text::cache_key_v2(
            &h,
            "litert-lm",
            "gemma-4-E2B-it.litertlm",
            crate::ai::PROMPT_VERSION,
            "en",
            "ko",
            "auto",
            "g1",
        );
        let k3 = crate::text::cache_key_v2(
            &h,
            "llama-cpp",
            "Hy-MT3-1.8B-Q4_K_M.gguf",
            crate::ai::PROMPT_VERSION,
            "ja",
            "ko",
            "auto",
            "g1",
        );
        assert_ne!(k1, k2);
        assert_ne!(k1, k3);

        // Meta leakage & Qwen XML tag cleaning
        let leaked = "[Background Information]\nTopic: Test\n<context>old</context>\n<thought>hmm</thought>\n번역: 안녕하세요.";
        assert_eq!(
            clean_general_slm_output("Hello.", leaked),
            "안녕하세요."
        );
        let rep_leak = inspect_translation_pollution(
            ModelFamily::Qwen35,
            "Hello.",
            leaked,
            "안녕하세요.",
            "Korean",
            &[],
        );
        assert!(rep_leak.meta_leaked);
        assert!(rep_leak.needs_retry());

        // Japanese Kana/Kanji residue >= 15% with DNT exemption
        let dnt = ["アルカディア"];
        let rep_ja = inspect_translation_pollution(
            ModelFamily::Qwen35,
            "アルカディアの魔法が発動した。",
            "アルカディアの魔法が発動한 것이다.",
            "アルカディアの魔法が発動한 것이다.",
            "Korean",
            &dnt,
        );
        assert!(rep_ja.excess_ja_cjk_residue);
        assert!(rep_ja.ja_cjk_residue_ratio >= 0.15);

        let rep_ja_dnt_ok = inspect_translation_pollution(
            ModelFamily::Gemma4,
            "アルカディアの魔法が発動した。",
            "アルカディア의 마법이 발동했다.",
            "アルカディア의 마법이 발동했다.",
            "Korean",
            &dnt,
        );
        assert!(!rep_ja_dnt_ok.excess_ja_cjk_residue);

        // Hy-MT3 line mismatch
        let rep_lines = inspect_translation_pollution(
            ModelFamily::HyMt3,
            "First line.\nSecond line.",
            "첫 번째 줄과 두 번째 줄.",
            "첫 번째 줄과 두 번째 줄.",
            "Korean",
            &[],
        );
        assert!(rep_lines.line_count_mismatch);
        assert!(rep_lines.needs_retry());

        // Marker corruption
        let rep_marker = inspect_translation_pollution(
            ModelFamily::Gemma4,
            "See [[0|link]] and [[img0]].",
            "[[0|링크]]를 보세요.",
            "[[0|링크]]를 보세요.",
            "Korean",
            &[],
        );
        assert!(rep_marker.markers_corrupted);

        // Dynamic max_tokens: max(48, ceil(src_tokens * 2.4))
        assert_eq!(
            estimate_max_output_tokens_for_prompt(10, "hi", "Korean", 2048),
            48
        );
        assert_eq!(
            estimate_max_output_tokens_for_prompt(100, "long", "Korean", 2048),
            240
        );
        assert!(ModelFamily::HyMt3.capabilities().supports_kv_prefix_reuse);
        assert!(!ModelFamily::Qwen35.capabilities().supports_kv_prefix_reuse);
    }

    #[test]
    fn test_step3_short_paragraph_batching_and_kv_prefix_flags() {
        let items = vec![
            ("p0".into(), "Short line one.".into(), "paragraph".into()),
            ("p1".into(), "Short [[0|line]] two.".into(), "paragraph".into()),
            ("p2".into(), "Short [[img0]] three.".into(), "paragraph".into()),
            ("h0".into(), "Section Heading".into(), "heading".into()),
            ("p3".into(), "Another paragraph.".into(), "paragraph".into()),
        ];
        let packed = pack_short_paragraphs(&items);
        assert_eq!(packed.len(), 3);
        assert_eq!(packed[0].len(), 3);
        assert_eq!(packed[1].len(), 1);
        assert_eq!(packed[2].len(), 1);

        let sources = vec![
            "Short line one.".into(),
            "Short [[0|line]] two.".into(),
            "Short [[img0]] three.".into(),
        ];
        let ok = unpack_short_paragraph_batch(
            &sources,
            "<p0>짧은 줄 하나.</p0>\n<p1>짧은 [[0|줄]] 둘.</p1>\n<p2>짧은 [[img0]] 셋.</p2>",
            "Korean",
            ModelFamily::Gemma4,
            &[],
        );
        assert_eq!(
            ok.unwrap(),
            vec![
                "짧은 줄 하나.".to_string(),
                "짧은 [[0|줄]] 둘.".to_string(),
                "짧은 [[img0]] 셋.".to_string(),
            ]
        );
        // Tag mismatch -> fallback (None)
        assert!(unpack_short_paragraph_batch(
            &sources,
            "<p0>하나.</p0>\n<p2>셋.</p2>",
            "Korean",
            ModelFamily::Gemma4,
            &[],
        )
        .is_none());
        // Extra tag -> fallback (None)
        assert!(unpack_short_paragraph_batch(
            &sources,
            "<p0>하나.</p0><p1>[[0|둘]].</p1><p2>[[img0]] 셋.</p2><p3>초과.</p3>",
            "Korean",
            ModelFamily::Gemma4,
            &[],
        )
        .is_none());
        // Dropped marker -> fallback (None)
        assert!(unpack_short_paragraph_batch(
            &sources,
            "<p0>하나.</p0><p1>둘.</p1><p2>[[img0]] 셋.</p2>",
            "Korean",
            ModelFamily::Gemma4,
            &[],
        )
        .is_none());

        // KV prefix reuse capabilities per family
        assert!(ModelFamily::HyMt2.capabilities().supports_kv_prefix_reuse);
        assert!(ModelFamily::HyMt3.capabilities().supports_kv_prefix_reuse);
        assert!(ModelFamily::Gemma4.capabilities().supports_kv_prefix_reuse);
        assert!(!ModelFamily::Qwen35.capabilities().supports_kv_prefix_reuse);
    }

    #[test]
    fn test_family_postprocess_cleaners() {
        let src = "See [[0|the link]] and [[img0]] here.";
        let qwen_raw = "<think>Let me translate carefully.\nKeep markers.</think>\nTranslation: \"```text\n[[0|링크]]와 [[img0]]를 여기에서 보세요.\n```\"<|im_end|>";
        assert_eq!(
            clean_output_for_family(ModelFamily::Qwen35, src, qwen_raw),
            "[[0|링크]]와 [[img0]]를 여기에서 보세요."
        );
        let qwen_raw_fence_first =
            "<think>step</think>\n```\n번역: \"[[0|링크]] 및 [[img0]] 확인.\"\n```<|endoftext|>extra";
        assert_eq!(
            clean_output_for_family(ModelFamily::Qwen35, src, qwen_raw_fence_first),
            "[[0|링크]] 및 [[img0]] 확인."
        );
        let gemma_raw =
            "<|channel>thought\nTranslate accurately without extra text.<channel|>\n번역: \"[[0|링크]]와 [[img0]]를 확인하세요.\"<turn|>";
        assert_eq!(
            clean_output_for_family(ModelFamily::Gemma4, src, gemma_raw),
            "[[0|링크]]와 [[img0]]를 확인하세요."
        );
        let gemma_unclosed = "[[0|링크]]와 [[img0]]<|channel>thought\nwait";
        assert_eq!(
            clean_output_for_family(ModelFamily::Gemma4, src, gemma_unclosed),
            "[[0|링크]]와 [[img0]]"
        );
    }

    #[test]
    fn test_family_stop_markers() {
        assert!(has_stop_marker_for_family(
            ModelFamily::HyMt3,
            "done<｜hy_place▁holder▁no▁2｜>"
        ));
        assert!(has_stop_marker_for_family(
            ModelFamily::Qwen35,
            "done<|im_end|>"
        ));
        assert!(has_stop_marker_for_family(
            ModelFamily::Qwen35,
            "done<|endoftext|>"
        ));
        assert!(has_stop_marker_for_family(
            ModelFamily::Qwen35,
            "done<|im_start|>"
        ));
        assert!(!has_stop_marker_for_family(
            ModelFamily::Qwen35,
            "done<turn|>"
        ));
        assert!(has_stop_marker_for_family(
            ModelFamily::Gemma4,
            "done<turn|>"
        ));
        assert!(has_stop_marker_for_family(
            ModelFamily::Gemma4,
            "done<|turn>"
        ));
        assert!(has_stop_marker_for_family(
            ModelFamily::Gemma4,
            "done<end_of_turn>"
        ));
        assert!(has_stop_marker_for_family(
            ModelFamily::Gemma4,
            "done<start_of_turn>"
        ));
    }
}
