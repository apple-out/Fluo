# Fluo v0.1.2 온디바이스 번역 고도화 & iOS LiteRT-LM 전환 작업 일지

- **작업 브랜치**: `feat/fluo-litert-gemma4-upgrade`
- **실행 모드**: 완전 자율 실행 (AFK, `Step 0` → `Step 4`)
- **원격/파괴적 명령 금지**: `git push`, `git reset --hard`, `git clean -fd`, `git checkout -- .` 미사용
- **기존 미커밋 작업 보존**: 브랜치 생성 시 기존 워킹 트리의 `ios/FluoIOS/ModelCatalog.swift`, `ios/rust-core/src/lib.rs`, `tauri-app/src-tauri/src/hy_mt2.rs` (이전 단계의 다중 모델 패밀리 베이스라인) 보존, 미추적 문서/바이너리 파일은 스테이징하지 않음.

---

## Step 0: 코드베이스 진단 및 외부 SDK/모델 사전 검증

### ① 확인된 외부 SDK / 모델 사실
1. **iOS 빌드 타겟 (`ios/project.yml`, `.github/workflows/ios-build.yml`)**
   - Minimum Deployment Target: `iOS 16.0` (`IPHONEOS_DEPLOYMENT_TARGET = 16.0`)
   - Swift Version: `5.9`
   - 프로젝트 생성 도구: `XcodeGen` (`ios/project.yml`)
   - GitHub Actions CI: `macos-26` + `Xcode 26+` (`iOS 26 SDK`), `CODE_SIGNING_ALLOWED=NO` 미서명 IPA 빌드
2. **공식 SPM 패키지 `https://github.com/google-ai-edge/LiteRT-LM` (`LiteRTLM`)**
   - 최신 안정 릴리즈 태그: **`v0.21.0`** (`2026-12-17`, `swift-tools-version: 5.9`, `.iOS(.v15)` 지원 → `iOS 16.0` / `Swift 5.9`와 즉시 호환)
   - 사전 빌드 바이너리 타겟: `CLiteRTLM.xcframework.zip` (`v0.21.0`)
   - 검증된 Swift API 시그니처 (`v0.21.0` `swift/` 소스 기준):
     - `Backend`: `.cpu(threadCount: Int? = nil)` 및 `.gpu` **두 케이스만 존재** (`.npu` 케이스는 `v0.21.0` 및 `nightly 0.22.0-20261229` 모두 미노출). iOS에서 `backend: nil`은 CPU 기본값이므로 **반드시 `backend: .gpu` 명시** 필요. `visionBackend: nil`, `audioBackend: nil`로 두어 비전/오디오 실행기 로드 생략.
     - `try EngineConfig(modelPath: String, backend: Backend? = nil, visionBackend: Backend? = nil, audioBackend: Backend? = nil, maxNumTokens: Int? = nil, cacheDir: String? = nil, loraRank: Int? = nil, audioLoraRank: Int? = nil, activationDataType: ActivationDataType? = nil, speculativeDecodingConfig: SpeculativeDecodingConfig? = nil)`
     - `public actor Engine`: `init(engineConfig:)`, `try await engine.initialize()`, `try await engine.createConversation(with config: ConversationConfig? = nil) throws -> Conversation`
     - `ConversationConfig(systemMessage: Message? = nil, initialMessages: [Message] = [], tools: [ToolProtocol] = [], samplerConfig: SamplerConfig? = nil, ..., thinkingConfig: ThinkingConfig? = nil, automaticToolCalling: Bool = true, ...)`
       - 주의: `Message("")`는 빈 콘텐츠 `precondition` 트랩이 발생하므로 `systemPrompt`가 비어 있지 않을 때만 `Message(systemPrompt, role: .system)` 전달.
     - `try SamplerConfig(topK: Int, topP: Float, temperature: Float, seed: Int = 0)` (`topK > 0` 필수)
     - `ThinkingConfig(enableThinking: Bool = true, thinkingTokenBudget: Int = -1)` → Thinking 완전 비활성화: `ThinkingConfig(enableThinking: false, thinkingTokenBudget: 0)`
     - `RepetitionPenaltyConfig(repetitionPenalty: Float? = nil, presencePenalty: Float? = nil, frequencyPenalty: Float? = nil, windowSize: Int? = nil)`
     - 스트리밍/취소: `conversation.sendMessageStream(_ message: Message, ..., repetitionPenaltyConfig: RepetitionPenaltyConfig? = nil, ..., maxOutputTokens: Int? = nil, thinkingConfig: ThinkingConfig? = nil) -> AsyncThrowingStream<Message, Error>`
       - 마지막 청크는 `chunk.finishReason != nil`로 종료 표시.
       - `try conversation.cancel()`은 활성 스트림(`sendMessageStream`)을 취소하고 대화를 `isAlive == false` 상태로 전환하므로 이후 반드시 `conversation.close()` 호출 후 새 `Conversation` 생성 필요.
       - `try conversation.getTokenCount() -> Int`로 현재 KV 캐시 토큰 점유율 조회 가능.
3. **Hugging Face `litert-community/gemma-4-E2B-it-litert-lm` (공개 비인증 저장소)**
   - 기본 GPU용: `gemma-4-E2B-it.litertlm`
     - URL: `https://huggingface.co/litert-community/gemma-4-E2B-it-litert-lm/resolve/main/gemma-4-E2B-it.litertlm?download=true`
     - 크기: `2,481,831,936` bytes (~2.31 GB)
     - SHA-256: `3bbd6af6e175fec302cf1a0ebbbf13a0dd15a446215e20abec980042d9f27415`
     - 공식 iPhone 17 Pro GPU 벤치마크: Prefill `2,878 tok/s`, Decode `56.5 tok/s`, TTFT `0.3s`, CPU/GPU 메모리 `~1,450 MB`
   - 선택적 CoreAI/NPU 4k 참조용: `gemma-4-E2B-it_coreai_4k.litertlm`
     - URL: `https://huggingface.co/litert-community/gemma-4-E2B-it-litert-lm/resolve/main/gemma-4-E2B-it_coreai_4k.litertlm?download=true`
     - 크기: `3,193,123,456` bytes (~2.97 GB)
     - SHA-256: `b2fd0e7f8e1c13ff99b4046b1d6184595e8ad607c71ad8dba1b46f08c858293e`
     - 현재 `LiteRTLM` Swift SDK에 `Backend.npu`가 미노출이므로 UI에서 안내 배지와 함께 게이트 처리.

### ② 코드베이스 진단 요약
- **캐시 키 결함**:
  - iOS `TranslationEngine.makeCacheKey`: `v11|\(targetLanguage)|\(style)|\(trimmed)`로 `model_id`, `runtime_id`, `prompt_version`, `source_lang`, `glossary_hash` 전부 누락.
  - PC `text::cache_key` / `lib.rs`: `settings.model.trim()`과 `glossary_hash`는 포함되었으나 `runtime_id`(예: `llama-cpp`) 및 `source_lang`이 미포함, 또한 탭 복원용 `page_translations` 테이블은 `(url, source_hash, target_language, style)` 키만 사용하여 모델 전환 시 오염 가능.
- **`[Background Information]` 오염 및 캡핑**:
  - PC `push_history_pair` 및 iOS `sent_history.push`에서 재시도/경고/검증 실패 판정된 출력까지 적재될 여지가 있었음.
  - 명시적 토큰 캡핑(모바일 최근 1~2문장 / ~120토큰, PC 최근 2~3문장 / ~200토큰)과 `Topic:` 제목 단어 치환 금지 안내 보강 필요.
- **모델 패밀리별 결함**:
  - `Qwen 3.5`: 대괄호 헤더(`[Background Information]`, `[Source Text]`) 대신 `<context>...</context>` / `<source>...</source>` XML 격리 및 빈 `<think>\n\n</think>\n` 프리필 필요.
  - `Hy-MT3`: `temp = 0.1`, `top_p = 0.85`, `top_k = 20`, `repeat_penalty = 1.05` 및 다중 라인 수 불일치 시 단일 문장/줄 단위 폴백 재번역 필요.
  - `Gemma 4`: 시스템 프롬프트에 순수 번역문 전용, 대화문 존댓말/반말 일관성, 고유명사 표기 일관성 규칙 고정 필요.
- **DOM / 스크립트 구조**:
  - `content_extract.js`에 이미 `IntersectionObserver` + `window.__tbGetViewportOrder()`가 구현되어 있어, 이를 확장해 `__tbGetViewportSlice(bufferScreens)` 및 디바운스 `viewport-changed` 메시지를 추가하면 PC 호환성을 깨뜨리지 않고 iOS 지연 큐를 연결할 수 있음.
  - `inline_translate.js`는 현재 배치 적용마다 `document.querySelectorAll("[data-rb-inline-key]")` 전체 스캔과 `style.textContent` 재할당을 수행하므로 대상 노드 최소 갱신으로 최적화 가능.
- **빌드 환경 메모**:
  - Windows의 실제 Ninja 경로는 `C:\Program Files\Microsoft Visual Studio\18\Community\Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja\ninja.exe` (`\Common7\IDE\` 포함).
  - 현재 실행 환경은 Windows이므로 `xcodebuild` / Swift 컴파일러는 실행 불가 → Rust 코어(`ios/rust-core`, `tauri-app/src-tauri`)는 실제 `cargo check` / `cargo test`로 검증하고 Swift는 정적 교차검증 + Mac/Xcode 체크리스트로 마감.

### ③ 실행한 커맨드 & 결과
- `git checkout -b feat/fluo-litert-gemma4-upgrade`: 성공 (기존 수정 파일 보존)
- GitHub API / Hugging Face API 조회: `LiteRT-LM v0.21.0` 및 `gemma-4-E2B-it.litertlm` 해시·용량 확인 완료
- 초기 `ios/rust-core` `cargo check`: Ninja 경로 오기재(`\Common7\IDE\` 누락)로 실패 → Step 1에서 올바른 경로로 수정해 검증 예정.

### ④ 복귀 후 확인 포인트
- `git log main..HEAD --oneline`으로 Step 0~4 커밋 검토 가능.
- 실제 `LiteRT-LM` SPM 링크 및 GPU/발열/메모리 측정은 Mac/Xcode + iPhone 실기에서 진행 필요.

---

## Step 1: 공용 번역 코어 버그 수정 & 모델 패밀리별 실전 튜닝 (Rust PC + iOS)

### ① 핵심 변경점
- **캐시 키 오염 차단 (PC & iOS 공통)**
  - `tauri-app/src-tauri/src/text.rs`: `detect_source_lang_tag()` 및 `cache_key_v2(source_hash, runtime_id, model_id, prompt_version, source_lang, target_language, style, glossary_hash)` 추가 (`PROMPT_VERSION = "v15"`).
  - `tauri-app/src-tauri/src/lib.rs`, `browser.rs`: `scoped_page_style_key()`로 `page_translations` 탭 복원 키에도 `provider | model_id | prompt_version` 포함.
  - `ios/rust-core/src/lib.rs`: 순수 Rust FIPS-180-4 SHA-256(`sha256_hex_ios`), `IOS_PROMPT_VERSION = "fluo-ios-v15"`, `build_ios_cache_key(...)` 구현.
- **`[Background Information]` 오염 방지 및 캡핑**
  - 재시도/오염/품질 결함 판정 결과는 히스토리에 적재하지 않도록 가드(`!retried && !pollution.needs_retry() && !quality.has_any_defect()`).
  - 토큰 캡핑: 모바일(`ios/rust-core`) 최근 1~2문장 / **120토큰 이내**, PC(`hy_mt2.rs`) 최근 2~3문장 / **200토큰 이내**.
  - `Topic:`에 장르/배경 참고 힌트 전용(제목 단어로 본문 치환 금지) 명시.
- **모델 패밀리 어댑터 튜닝 (`HyMt2`, `HyMt3`, `Qwen35`, `Gemma4`)**
  - `Gemma 4`: 시스템 프롬프트에 순수 번역문 전용, 대화문 존댓말/반말 어조 일관성, 고유명사/인명 표기 일관성 규칙 고정 (`temp=0.15, top_p=0.90, top_k=40, repeat_penalty=1.05`).
  - `Qwen 3.5`: 대괄호 헤더 폐기, `<context>`(`<topic>`, `<glossary>`, `<recent_context>`) / `<source>` XML 격리 + 빈 `<think>\n\n</think>\n` 프리필 (`temp=0.20, top_p=0.85, top_k=20, min_p=0.05, repeat_penalty=1.05`).
  - `Hy-MT3`: `temp=0.10, top_p=0.85, top_k=20, repeat_penalty=1.05` 및 입력/출력 줄 수 불일치 시 단어 중간 절단 없이 즉시 단일 줄/문장 분할 폴백.
- **공통 후처리·오염 감지·동적 `max_tokens`**
  - `<think>`, `<thought>`, `<|channel>thought`, `<context>`, `<source>`, 메타 헤더(`[Background Information]`, `[Source Text]`, `[출처 텍스트]`, `->`) 제거 및 `OutputPollutionReport` 감지.
  - 일본어/한자 잔존 비율 검사(DNT 보호 용어 제외, 15% 이상 또는 가나 2자 이상+10% 이상) 및 마커 무결성 검증 실패 시 클린 컨텍스트 재시도.
  - `estimate_max_output_tokens_for_prompt`: `max(48, ceil(input_tokens * 2.4))`로 통일.
- **Rust C-ABI 분리 (`ios/rust-core/include/fluo_ios_core.h`, `ios/rust-core/src/lib.rs`, `Cargo.toml`)**
  - `crate-type = ["staticlib", "rlib"]`로 Windows 호스트 `cargo test --lib` 가능화 (iOS `libfluo_ios_core.a` 산출물 동일).
  - 신규 C-ABI: `fluo_prepare_translation_request`, `fluo_postprocess_translation`, `fluo_pack_short_paragraph_batch`, `fluo_unpack_short_paragraph_batch`.

### ② 빌드 / 테스트 결과
- `tauri-app/src-tauri`: `cargo test --release --features vulkan,universal-cpu --lib` → **`96 passed; 0 failed; 2 ignored`** (`test_step1_cache_pollution_and_line_mismatch_guards` 포함).
- `ios/rust-core`: `cargo test --lib` → **`4 passed; 0 failed`** (`test_ios_cache_key_separation`, `test_ios_cabi_prepare_and_postprocess`, `test_ios_short_paragraph_batching_and_fallback`, `test_ios_dynamic_max_tokens_and_hymt3_line_mismatch`).
- `rustfmt --check --edition 2021 ios/rust-core/src/lib.rs` → 종료 코드 `0`, Edition 2024 문법(`&& let`, `is_none_or`, `is_some_and`) `0 matches`.

### ③ 자가 수정 사항
- Windows `ios/rust-core` 초기 컴파일에서 `IosGlossaryRule.dnt` → `do_not_translate` 필드명 및 `build_pure_family_prompts` 슬라이스 타입(`&[&IosGlossaryRule]`) 불일치 9건 즉시 수정 후 전체 통과.
- `text::cache_key`, `build_prompt_ext`, `clean_translation_output` 레거시 함수 `#[allow(dead_code)]` 정리.

---

## Step 2: iOS 교체 가능 런타임 추상화 & `LiteRT-LM` (Gemma 4 E2B) 구현

### ① 핵심 변경점
- **SPM & CI 연동**
  - `ios/project.yml`: `LiteRTLM` SPM 패키지(`https://github.com/google-ai-edge/LiteRT-LM`, `from: 0.21.0`) 선언 및 `FluoIOS` 타겟 의존성 추가.
  - `.github/workflows/ios-build.yml`: `xcodebuild`에 `-clonedSourcePackagesDirPath build/SourcePackages` 추가.
- **교체 가능 런타임 계층 (`ios/FluoIOS/Runtime/`)**
  - `TranslationRuntime.swift`: `RuntimeKind` (`.liteRTLM`, `.llamaCpp`, `.coreMLANE`), `RuntimeGenerationOptions`, `TranslationRuntime` 프로토콜(`load`, `unload`, `generate`, `cancelCurrent`, `notifyBatchCompleted`, `isLoaded`).
  - `LlamaCppRuntime.swift`: 기존 `llama-cpp-2` C-ABI 경로 래핑(A/B 비교 및 폴백 유지).
  - `CoreMLANERuntime.swift`: Plan B Core ML ANE 예약 스텁.
  - `LiteRTLMRuntime.swift`: `#if canImport(LiteRTLM)` 조건부 컴파일로 공식 `v0.21.0` API 적용.
    - 순수 텍스트 전용(`backend: .gpu`, `visionBackend: nil`, `audioBackend: nil`, GPU 실패 시 `.cpu()` 폴백).
    - `ThinkingConfig(enableThinking: false, thinkingTokenBudget: 0)`을 `ConversationConfig` 및 `sendMessageStream` 양쪽에 고정.
    - 컴파일 캐시 경로 `Library/Caches/LiteRTCache`(백업 제외).
    - `Message("")` 빈 문자열 트랩 방어(`nil` 전달).
    - 배치 완료 또는 KV 점유율 70%(`getTokenCount()`) 도달 시 세션 자동 리셋, `cancel()` 후 `close()` 처리.
    - `#else` 스텁으로 SPM 미링크 환경에서도 안전하게 컴파일 가능.
- **오케스트레이터 & Jetsam 방어 (`ios/FluoIOS/TranslationEngine.swift`)**
  - 런타임/모델/컨텍스트 전환 시 반드시 기존 인스턴스 `await unload()` 완료 후 신규 로드.
  - `.liteRTLM` 경로는 `fluo_prepare_translation_request` → `runtime.generate` → `fluo_postprocess_translation` C-ABI 파이프라인 연동(오염/마커 손상/잔존 시 세션 리셋 + 클린 단일 문장 재시도, 클린 출력만 `pageHistory` 적재).
  - `CryptoKit` SHA-256 기반 캐시 키에 `runtime_id` + `model_id` + `prompt_version` + `source_lang` + `target_lang` + `style` + `glossary_hash` 전부 포함.
- **카탈로그 & HTTP Range 이어받기 다운로더 (`ios/FluoIOS/ModelCatalog.swift`, `FeatureSheets.swift`)**
  - 검증된 `gemma-4-E2B-it.litertlm` (`2,481,831,936` B, SHA-256 `3bbd6af6...`) 및 NPU 대기 참조 `gemma-4-E2B-it_coreai_4k.litertlm` (`3,193,123,456` B, SHA-256 `b2fd0e7f...`, `requiresNPURuntime: true`) 추가.
  - `URLSessionDataDelegate` 스트리밍 `.part` 파일 저장 + HTTP `Range: bytes=<offset>-` 이어받기 + `416` 자동 초기화 + 정확한 바이트 크기 및 스트리밍 SHA-256 검증 + 손상 `.part` 자동 삭제.
  - `FeatureSheets.swift`: 6GB 이하 RAM 기기(`physicalMemory < 7.2GB`)에서 `Gemma 4 E2B` / `8gb` 모델 선택 시 주황색 경고 배지 표시, NPU 대기 모델 배지 및 이어받기 버튼 표시.

### ② 검증 결과
- 정적 C-ABI 심볼 교차검증: Swift → `fluo_ios_core.h` → `ios/rust-core/src/lib.rs` 10개 심볼 100% 일치 확인.
- `ios/project.yml` SPM 문법 및 `.github/workflows/ios-build.yml` 경로 정합성 확인.
- Mac/Xcode 미보유 환경이므로 실제 `xcodebuild` / `LiteRTLM` 링크 검증은 최종 체크리스트에 명시.

---

## Step 3: 체감 속도·발열 핵심 튜닝 (뷰포트 우선 지연 번역 + 스마트 배칭 + KV 프리픽스 + DOM 최소 갱신)

### ① 핵심 변경점
- **뷰포트 우선 지연 번역 (`tauri-app/src-tauri/src/content_extract.js`, `ios/FluoIOS/BrowserStore.swift`)**
  - 기존 `window.__tbGetViewportOrder()` 유지(PC 100% 호환).
  - 신규 `window.__tbGetViewportSlice(bufferScreens = 1.5)` 추가: 이미 번역된 형제 노드를 제외한 `{ seq, visibleKeys, bufferKeys, remainingCount }` 반환.
  - 180ms 디바운스 `viewport-changed` 메시지를 실제 WKScriptMessageHandler(`fluoAction`)로 전송.
  - iOS `BrowserStore`: 온디바이스 기본 모드에서 `visibleKeys` → `bufferKeys` (발열 `.serious`/`.critical` 시 1.5화면 → 0.5화면 축소)만 번역 후 즉시 `notifyBatchIdle()` 호출. 스크롤 시 이전 미시작 작업을 취소하고 새 화면을 우선 처리, 수동 전체 번역(`fullPageManual == true` / `forceRetranslate == true`)과 충돌 없음.
- **스마트 단문 배칭 (`<p0>...</p0>`)**
  - `tauri-app/src-tauri/src/hy_mt2.rs`: `pack_short_paragraphs`, `unpack_short_paragraph_batch` 추가 + 단위 테스트.
  - `ios/FluoIOS/BrowserStore.swift`: LiteRT-LM 경로에서 2~4개 단문(`<= 95자`, 총 `<= 200자`, 마커 포함) 묶음 번역 후 태그 수/순서/마커 불일치 시 즉시 단일 문단 폴백.
- **PC KV 캐시 프리픽스 재사용 제어 (`tauri-app/src-tauri/src/hy_mt2.rs`)**
  - `ModelFamilyCapabilities.supports_kv_prefix_reuse` 도입 (`HyMt2`/`HyMt3`/`Gemma4`: `true`, `Qwen35`: `false`).
  - `seq0` 부분 캐시 삭제(`clear_kv_cache_seq`) 재사용을 플래그로 게이트하고, 비호환 시 전체 클린 초기화 폴백.
- **DOM 최소 갱신 (`tauri-app/src-tauri/src/inline_translate.js`)**
  - `style.dataset.rbCssKey` 비교로 동일 스케일/줄간격 시 `style.textContent` 재할당 생략(전체 리플로우 방지).
  - 배치 적용마다 전체 `querySelectorAll("[data-rb-inline-key]")` 스캔 대신 대상 `item.key` 및 `nextElementSibling`만 직접 조회.
- **iOS 캐시 키 전수 연결 (`ios/FluoIOS/BrowserStore.swift`)**
  - `edit`, `retranslateSingleParagraph`, `translateActiveTab` 내 모든 `cachedTranslation`/`storeCachedTranslation` 호출에 `modelId`, `runtimeId`, `glossaryHash` 명시 전달.

### ② 빌드 / 테스트 결과
- `tauri-app/src-tauri`: `cargo test --release --features vulkan,universal-cpu --lib` → **경고 0개**, **`97 passed; 0 failed; 2 ignored`** (`test_step3_short_paragraph_batching_and_kv_prefix_flags` 포함).
- `ios/rust-core`: `cargo test --lib` → **경고 0개**, **`4 passed; 0 failed`**.
- `tauri-app`: `npm.cmd run check` → **`0 errors and 0 warnings`**.

---

## Step 4: 실사용 안정화 & 실기 평가용 텔레메트리 HUD

### ① 핵심 변경점
- **실기 평가용 텔레메트리 & HUD (`ios/FluoIOS/Runtime/TranslationTelemetry.swift`)**
  - 기록 항목: 활성 런타임·모델 ID·`n_ctx`, 모델 로드 시간(s), 첫 화면(뷰포트) 완료 시간(s), 평균 디코딩 속도(tok/s), 현재/피크 `phys_footprint` MB (Mach `task_vm_info`), `os_proc_available_memory` MB (iOS), `thermalState` 현재값 및 변화 이력(`nominal` → `fair` → `serious` → `critical`), 배치 성공률·단문 폴백 횟수·캐시 적중률.
  - `TelemetryHUDOverlay`: 접기/펼치기 가능한 반투명 미니 오버레이 + 원탭 `Copy` / `Reset` 버튼.
  - `exportReportString()`: 클립보드 붙여넣기용 텍스트 리포트 생성.
- **설정 연동 및 UI (`DataStore.swift`, `FeatureSheets.swift`, `ContentView.swift`)**
  - `FluoUserDataSnapshot`에 `showTelemetryHUD: Bool = false`, `prefer2048ContextOn8GB: Bool = false` 추가(하위 호환 `decodeIfPresent`).
  - 설정 화면에 `실기 평가 & 텔레메트리 (Telemetry)` 섹션 추가(HUD 토글, 8GB+ `n_ctx 2048` 토글, 리포트 복사, 초기화).
  - `TranslateSheet`에 수동 `전체 페이지 순차 번역 실행` 보조 버튼 추가(기본 인라인/이중언어는 빠른 뷰포트 우선 지연 모드 유지).
- **모바일 실사용 안정성 가드 (`FluoIOSApp.swift`, `BrowserStore.swift`, `TranslationEngine.swift`)**
  - 백그라운드 전환(`scenePhase == .background`): 지연/진행 중 번역 큐 일시정지 + 활성 탭 ID 기억 + 안전 언로드(`markForAutoReload: true`), 복귀 시(`.active`) 지연 번역 자동 재개.
  - 메모리 경고(`UIApplication.didReceiveMemoryWarningNotification`): 대기 큐 즉시 중단 + 인메모리 캐시 정리(`pruneMemoryCache`) + 비활성 탭 슬립(`keepCount: 1`) + 유휴 또는 `availableMemoryMB < 350` 시 안전 언로드.
  - 발열 스로틀(`thermalState >= .serious`): 배치 간 `200ms` 쿨다운 + 선행 버퍼 축소(`1.5` 화면 → `0.5` 화면).

### ② 최종 회귀 검증 결과
- `ios/rust-core`: `cargo check` 통과 + `cargo test --lib` **`4 passed; 0 failed`** (경고 0개).
- `ios/rust-core/src/lib.rs`: `rustfmt --check --edition 2021` 종료 코드 `0`, Edition 2024 문법(`&& let`, `is_none_or`, `is_some_and`) `0 matches`.
- `tauri-app/src-tauri`: `cargo test --release --features vulkan,universal-cpu --lib` **`97 passed; 0 failed; 2 ignored`** (경고 0개).
- `tauri-app`: `npm.cmd run check` (**`0 errors and 0 warnings`**), `npm.cmd run build` (프로덕션 정적 번들 빌드 성공).
- 정적 Swift / C-ABI 감사: `ios/FluoIOS` Swift **18개 파일 중괄호 밸런스 100% 일치**, `fluo_ios_core.h` ↔ `ios/rust-core/src/lib.rs` **11개 C-ABI 심볼 누락 0건**, `FeatureSheets.swift` 전체 번역 버튼 중복 삽입 정리 완료(정확히 1개).
- 자가 수정 이력:
  - `ios/rust-core` 초기 `cargo check` 실패 원인(`Step 0`에서 잘못된 Ninja 경로로 캐시된 `llama-cpp-sys-2-7ef2214121774515`) 제거 후 재실행 통과.
  - `FeatureSheets.swift`의 `if !store.currentHost.isEmpty {` 다중 매칭으로 생긴 중복 버튼 4건 즉시 제거 및 `1개` 확인.

---

## 최종 요약 (Final Summary)
- **캐시 오염 차단**: PC & iOS 모두 `model_id` + `runtime_id` + `prompt_version` + `source_lang` + `target_lang` + `style` + `glossary_hash` 반영.
- **웹소설 실기 결함 해결**: `Gemma 4` 어조/고유명사/순수 출력 프롬프트, `Qwen 3.5` XML 격리 + `<think>\n\n</think>\n` 프리필 + 메타 유출 감지, `Hy-MT3` `temp=0.1` + 줄 수 불일치 분할 폴백, 일본어/한자 잔존 가드(DNT 면제), `[Background Information]` 클린 적재 + 토큰 캡핑(모바일 120 / PC 200).
- **iOS 런타임 전환 준비 완료**: `TranslationRuntime` 프로토콜 뒤로 `LiteRTLMRuntime` (`Gemma 4 E2B`, GPU, thinking OFF, 영구 캐시), `LlamaCppRuntime`, `CoreMLANERuntime` (Plan B 스텁) 완전 분리. HTTP `Range` 이어받기 + SHA-256 검증 다운로더 탑재.
- **체감 속도·발열 튜닝**: `__tbGetViewportSlice` 기반 뷰포트 우선 지연 큐, `<p0>...</p0>` 단문 배칭 및 자동 폴백, `inline_translate.js` 최소 DOM 갱신, PC KV 프리픽스 재사용 플래그 제어.
- **관측 가능성 & 안정성**: 실시간 텔레메트리 HUD + 클립보드 리포트 + 백그라운드/메모리 경고/발열 가드 적용.

## 커밋 목록 (`git log main..HEAD --oneline`)
- `ee08785` `chore(step-0): initialize upgrade branch and record Step 0 audit`
- `21ad502` `fix(step-1): harden cache keys, family adapters, pollution guards, and iOS C-ABI`
- `ca6a0d5` `feat(step-2): add iOS TranslationRuntime abstraction, LiteRT-LM Gemma 4 runtime, and Range downloader`
- `126c876` `perf(step-3): add viewport-first lazy queue, short-paragraph batching, minimal DOM updates, and KV prefix guard`
- *(Step 4 커밋: `feat(step-4): add telemetry HUD, thermal/memory guards, and final upgrade report`)*

## Mac / Xcode & iPhone 실기 테스트 체크리스트
1. Mac(Xcode 26+)에서 `cd ios && xcodegen generate` 실행 후 `LiteRTLM` SPM `v0.21.0` 자동 해석 및 `CLiteRTLM.xcframework` 링크 확인.
2. `ios/rust-core` `cargo build --release --target aarch64-apple-ios --features metal` 빌드 성공 및 `libfluo_ios_core.a` 링크 확인.
3. `TranslationEngine.swift`, `LiteRTLMRuntime.swift`, `TranslationTelemetry.swift`(`os_proc_available_memory`, `task_vm_info`) Swift 5.9 컴파일 오류/경고 0건 확인.
4. 실기에서 **Gemma 4 E2B (`gemma-4-E2B-it.litertlm`)** 다운로드(중간 취소 → `이어받기` HTTP Range 동작 포함) 및 SHA-256 통과 확인.
5. 설정에서 **실시간 텔레메트리 HUD** 활성화 후 일본어 웹소설 페이지에서 10분 연속 스크롤 테스트:
   - `Thinking` / `<thought>` / 메타 헤더 유출 0건
   - 인라인 링크(`[[0|...]]`) 및 이미지(`[[img0]]`) 원형 보존
   - 대화문 존댓말/반말 일관성 및 고유명사 표기 일관성
   - `LiteRT-LM (GPU)` vs `llama.cpp (Metal)` (`Hy-MT2` / `Hy-MT3`) A/B 리포트 복사 저장.

## Core ML ANE (`CoreMLANERuntime`, Plan B) 전환 판단 기준표

| 지표 | 합격 (LiteRT-LM GPU 유지) | 주의 (추가 튜닝) | **Plan B 전환 트리거 (Core ML ANE)** |
| :--- | :--- | :--- | :--- |
| **첫 화면(뷰포트) 완료 시간** | `<= 3.5 s` | `3.5 ~ 6.0 s` | **`> 6.0 s`** |
| **평균 디코딩 속도 (8GB iPhone)** | `>= 25 tok/s` | `14 ~ 25 tok/s` | **`< 14 tok/s`** |
| **피크 메모리 (`phys_footprint`)** | `<= 1,850 MB` | `1,850 ~ 2,200 MB` | **`> 2,200 MB`** |
| **최소 가용 메모리 (`os_proc_available_memory`)** | `>= 350 MB` | `200 ~ 350 MB` | **`< 200 MB`** |
| **10분 연속 열람 시 발열 (`thermalState`)** | `nominal` ~ `fair` | 간헐적 `serious` | **`serious` 지속 / `critical` 도달** |
| **5회 탭 전환 · 백그라운드 복귀 안정성** | Jetsam 종료 `0회` | 메모리 경고 빈발 | **Jetsam 종료 `>= 1회`** |
| **단문 배치 성공률** | `>= 85%` | `65 ~ 85%` | **`< 65%` (배치 비활성 권장)** |

> **참고**: 상류 `google-ai-edge/LiteRT-LM` iOS Swift SDK에 `Backend.npu`가 정식 노출되면 `CoreMLANERuntime` 별도 포팅 전에 `LiteRTLMRuntime`에서 `gemma-4-E2B-it_coreai_4k.litertlm` + `.npu` 경로를 먼저 비교 평가할 것.
