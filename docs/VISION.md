# Vision: `paw` — The Ultimate Personal AI Agent

## The North Star

Build a **fully local, real-time, deeply Linux-integrated personal AI agent** — a genuine digital second brain that understands what is happening on your PC and in your work life the way a human collaborator would, acts on your behalf with minimal friction, and continuously improves over time.

Unlike general-purpose chat or coding agents that live inside a single terminal or browser tab, this system is an **ambient personal OS layer**:

- Always present (24/7 background autonomy + instant interactive presence when you are at your desk).
- Deeply grounded in your actual tools, projects, habits, and Linux desktop environment.
- Engineered from the ground up for **near-zero orchestration latency**, **hard-enforced safety guardrails**, and **complete ownership of your data and models**.

---

## What We Use It For First

The first real job is a **work assistant**: answer questions with evidence, open small reviewed pull requests, ask before anything sensitive, and remember what it learns. See the [Immediate Goal](IMMEDIATE_GOAL.md). Everything below stays the direction, but desktop, voice and AR work is frozen until the assistant is in daily use.

---

## Core Pillars of the Ultimate System

### 1. Deep Linux Desktop Awareness & Control
Linux (especially Wayland + Hyprland) exposes structured, event-driven interfaces that macOS and Windows hide behind brittle UI scraping. The agent should leverage the OS directly:

- **Compositor-native awareness:** Subscribe directly to Hyprland IPC events (`socket2.sock`) for instant window focus, workspace, layout, and lifecycle awareness.
- **Semantic UI reading:** Use D-Bus (notifications, media, portals, app trays, systemd) and AT-SPI2 (accessibility tree) before falling back to vision/OCR.
- **Zero-copy screen & audio streams:** Capture display frames and system/mic audio via PipeWire + DMA-BUF for real-time multimodal understanding without disk roundtrips.
- **Native control:** Execute actions via compositor dispatchers, D-Bus, CLI/APIs, and `uinput` / Wayland virtual keyboard & pointer protocols when GUI interaction is genuinely needed.

### 2. Real-Time Multimodal Interaction & AR Canvas
Interact with the computer naturally instead of exclusively through text prompts:

- **Low-latency voice loop:** Always-on local Voice Activity Detection (Silero VAD) + fast local speech-to-text + streaming speech synthesis with barge-in support.
- **Visual & webcam perception:** Real-time webcam input for presence, gestures, gaze/pointing, physical objects on your desk, or whiteboard/paper capture.
- **Augmented Reality virtual canvas:** A GPU-accelerated (`wgpu`) transparent Wayland `wlr-layer-shell` overlay turning your monitor + webcam into a shared visual workspace — highlighting UI elements the agent is referring to, showing live plan/approval overlays, pinning spatial notes, and reacting to visual/hand cues.

### 3. Two-Speed Cognitive Architecture (Feeling "Zero Latency")
Compiled systems code (Rust) eliminates orchestration overhead; smart routing eliminates perceived LLM latency:

- **Fast Path (System 1 — Local, <50–150ms):** Deterministic event handlers, local VAD/STT, frame-diffing, lightweight local classifiers/embeddings, and direct command execution for known intents.
- **Slow Path (System 2 — Deep Reasoning):** Frontier models initially for complex planning, coding, and synthesis — designed behind a clean provider interface so local models (`llama.cpp`, `vLLM`, SGLang, future fine-tuned specialist models) can drop in seamlessly as local hardware and open models evolve.

### 4. Living Second-Brain Memory
Memory that grows more useful over months rather than degrading into noisy vector-search soup:

- **Working memory:** Ephemeral ring buffer of active windows, clipboard, recent audio/chat, and running jobs.
- **Episodic memory:** Privacy-filtered, compressed timeline of work sessions, decisions, conversations, and task outcomes (automatically paused around password managers, private browsing, and secret files).
- **Semantic memory:** Structured, inspectable facts about your projects, teammates, preferences, workflows, and priorities. The human-readable Markdown files are the master copy, so you can audit, correct, version and take them to another agent. Databases and search indexes are rebuilt from them.
- **Fact history:** Each fact records its source, when it was last verified and what it replaced, so an outdated value is never recalled as current.
- **Procedural memory:** Reusable skills, scripts, and verified workflows distilled from past runs.
- **Background consolidation:** Periodic offline "sleep" passes that summarize raw logs into clean long-term memory and propose workflow improvements.

### 5. 24/7 Autonomous Agency with Hard Guardrails
An agent with full access to your PC and accounts must be **more trustworthy than a human intern, not less**:

- **24/7 background operations:** Continuously monitors your work ecosystem, triages incoming signals, executes safe/isolated tasks in the background, and communicates with you remotely across multiple chat channels — and eventually a dedicated Android companion app for fluent mobile control, approvals, and voice input.
- **Code-enforced policy kernel:** Safety boundaries live in the compiled daemon, never solely in LLM prompts. Every capability has an explicit risk tier, audit log, dry-run/diff preview, and approval gate for external or destructive side effects.
- **Prompt-injection resilience:** Untrusted external content (Slack messages from others, web pages, PR comments, emails) is strictly separated from trusted user instructions and can never directly unlock high-risk tools.

### 6. Evidence Before Claims
No model can be trusted never to make things up, so `paw` makes an unsupported claim hard to send:

- **Every factual claim points to a source:** a log line, a file and commit, a query result or a message.
- **Code checks the source** exists and that IDs, numbers and dates match; a second model checks that it supports the claim.
- **Unsupported claims are removed,** or the reply says they could not be confirmed.
- **Memory is a hint, not proof.** Anything that can change is checked live.

### 7. Self-Improving Ecosystem
The agent should get smarter and more capable over time in safe, measured ways. A change to a playbook is kept only if it passes the owner's private test cases:

1. **Workflow & skill synthesis:** Learning your recurring patterns and authoring new plugins, scripts, or memory rules.
2. **Self-hosted codebase evolution:** Once the core is running, the agent itself works on this very repository — implementing new connectors, fixing bugs, and optimizing subsystems inside isolated worktrees, verified by tests, and merged only after explicit human review.

---

## Non-Negotiable Architectural Principles

| Principle | What It Means in Practice |
| :--- | :--- |
| **Local-first & private** | Your memory, logs, credentials, and control plane live on hardware you own. No third-party cloud lock-in. |
| **Small core, infinite edges** | The core daemon handles routing, policy, state, memory, and scheduling. Every integration, UI surface, and model is a swappable plugin. |
| **Polyglot where it helps** | Core daemon & real-time pipelines in **Rust** for speed and safety; plugins and connectors can be written in Rust, Go, Python, or TypeScript over standard RPC/MCP. |
| **Deterministic safety** | Policy checks, approval tokens, workspace isolation, and secret redaction are enforced programmatically. |
| **Own the harness, rent the agent** | `paw` owns memory, permissions, approvals, scheduling and evidence checks. Replaceable coding agents and models do the thinking. |
| **Portable knowledge** | What the agent learns is plain files in a folder you own, useful without `paw`. |
| **Incremental value** | Every phase must be genuinely useful on its own — never years of abstract framework before real daily utility. |
