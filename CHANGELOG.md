# Changelog

## [0.1.1](https://github.com/itsemon245/paw/compare/v0.1.0...v0.1.1) (2026-12-29)


### Features

* **briefing:** implement RSS, Atom, and HN briefing plugin ([fe08cb9](https://github.com/itsemon245/paw/commit/fe08cb9a5fe4fb1c4648915e59941fcf8d5ce436))
* **channels:** add DiscordSurface and MatrixSurface adapters and pawd poll loops ([b274d7c](https://github.com/itsemon245/paw/commit/b274d7cbec220b4a6ccd11fc312a01e414b32f28))
* **cli:** add paw init, start, stop, restart, and doctor subcommands ([c3deb52](https://github.com/itsemon245/paw/commit/c3deb52a45a9fe7e0a1a29ab59a5dfbb5061ea68))
* **cli:** streamlined setup and lifecycle UX (make install, paw init/start/stop/doctor) ([f04f21f](https://github.com/itsemon245/paw/commit/f04f21f9ed150b6b3cd8b9df74a36ec278c99836))
* **core:** add Discord and Matrix channel configs and syt_ token redaction ([d4a6a20](https://github.com/itsemon245/paw/commit/d4a6a203738fe24a15e44904a909b8ea1148a37b))
* **core:** add paw-node wire protocol and gateway/nodes config ([57a0ffc](https://github.com/itsemon245/paw/commit/57a0ffcdac46b63d2c79c32ffc94ea4ecfe00187))
* **core:** add plugin traits, config settings, and store v2 ([9ae2957](https://github.com/itsemon245/paw/commit/9ae29579916c882f9788f3a6cf0b3d19270e3441))
* **core:** add safe pawd.env loader and default config/env paths ([8c71da5](https://github.com/itsemon245/paw/commit/8c71da5df621bb8de1b50f05e1438a89edd1b072))
* **daemon:** add authenticated HTTP+WS Gateway API and remote NodeRegistry ([307f62c](https://github.com/itsemon245/paw/commit/307f62c8dbe786d4c58ff3f3a5b978a8ea7819ad))
* **daemon:** add sd_notify, watchdog heartbeats, SIGTERM, and backoff ([27cc496](https://github.com/itsemon245/paw/commit/27cc496a29dccdcf050590efcea176a3d9b14017))
* **daemon:** add Telegram autocomplete, typing, and CLI streaming ([c0c96fd](https://github.com/itsemon245/paw/commit/c0c96fdddb6191394d62c166a2029f7f7353ebc4))
* **daemon:** auto-discover default config/env and manage atomic 0600 pawd.pid ([4d6ba84](https://github.com/itsemon245/paw/commit/4d6ba849bfe305f60f01355932b4a74444f4dd9b))
* **daemon:** wire Telegram polling, runtime approvals, and plugins ([37df72b](https://github.com/itsemon245/paw/commit/37df72ba38a73cd7b37de2d81d5a8581edf9e1f2))
* **deploy:** add systemd user unit, atomic rollout script, and ops guide ([82001f9](https://github.com/itsemon245/paw/commit/82001f93d2f0fca5e6079f0c8e7107354e05ef37))
* **deploy:** Milestone 1.4 systemd service, atomic rollout, and operational hardening ([8459955](https://github.com/itsemon245/paw/commit/8459955680ab216504c1edd0ccf5987f48ac850c))
* **install:** add SHA-256 verified one-line install.sh and offline test ([b675c23](https://github.com/itsemon245/paw/commit/b675c236526e04cd13365f0bc46ab31428981e57))
* **kernel:** implement Milestone 1.1 policy kernel, canonical hashing, and SQLite FTS5 store ([81b92d9](https://github.com/itsemon245/paw/commit/81b92d905ae81c1cef9683b765d97f366791816d))
* **llm:** add OpenAI-compatible embeddings client helper ([4ca0f09](https://github.com/itsemon245/paw/commit/4ca0f09c99b6358f362f41996a51fb80b9bd08a6))
* **llm:** extract structured tool calls from CLI brain backends ([53c69b1](https://github.com/itsemon245/paw/commit/53c69b12b0ef5488110764d3a86e94795e0c980e))
* **mcp:** add homelab-health and github-monitor reference stdio MCP servers ([aef82f0](https://github.com/itsemon245/paw/commit/aef82f01ea40eda6b87f1ca3be21437460f2f1bb))
* Milestone 1.3 plugin host, reference plugins, and daemon wiring ([44515e0](https://github.com/itsemon245/paw/commit/44515e0f821367c3fa758f9e880d9eec72c9bf2f))
* **node:** add paw-node remote capability node client and binary ([c42476a](https://github.com/itsemon245/paw/commit/c42476ab38e10aae1ab974377eec3b04fc6bd35d))
* **phase-2:** authenticated HTTP+WS Gateway API and paw-node remote capability protocol ([ea5ee13](https://github.com/itsemon245/paw/commit/ea5ee13eec2feb151b93c6f423cc611419298347))
* **phase-2:** Discord and Matrix ChannelHub adapters + reference stdio MCP servers ([fde3387](https://github.com/itsemon245/paw/commit/fde33878336f473c42c25ace8a686d8f4f099bca))
* **plugins:** add native registry, builtin loader, and MCP client ([6f47f00](https://github.com/itsemon245/paw/commit/6f47f00a958d0d9ec43aca705f299598b3ad995c))
* **runtime:** add nightly memory consolidation and memory CLI/IPC ([3bf3a9f](https://github.com/itsemon245/paw/commit/3bf3a9fa9119ea7ccd59350530e8a99d69ec41c8))
* **runtime:** implement Milestone 1.2 brain router, event bus, channels, and Unix IPC ([18e05ec](https://github.com/itsemon245/paw/commit/18e05ec140a4c55d76119ef058f6988cca5271dc))
* **slack:** implement Socket Mode listener and triage plugin ([fb958da](https://github.com/itsemon245/paw/commit/fb958da6de5308e3e872a10e0da1b971d80026cc))
* **store:** add v3 embeddings, hybrid recall, and Markdown projections ([5ec6edc](https://github.com/itsemon245/paw/commit/5ec6edcde4b6cc31a6e6fd7013fcd9a97b4d777e))
* **store:** Phase 2 hybrid FTS5+vector memory, Markdown projections, and nightly consolidation ([7c065e0](https://github.com/itsemon245/paw/commit/7c065e00fb1b2b11d7dd8bc973ed17b3e6949eac))
* **worktree:** implement isolated git worktree runner plugin ([c756bb0](https://github.com/itsemon245/paw/commit/c756bb0d4b663ac3021ab4f55d66c844454f23fc))


### Bug Fixes

* **channels:** harden Telegram, LLM, and MCP timeouts, response bounds, and env isolation ([f28c9bc](https://github.com/itsemon245/paw/commit/f28c9bc73cf721a2db221a3924603c765b98c0b1))
* **cli:** detach pawd, parse raw socket_path, and guide Telegram init ([80a70bd](https://github.com/itsemon245/paw/commit/80a70bdb56c02ae22c11a47474d0bd3288dcce33))
* **daemon:** block untrusted briefing.run, enforce job cancellation, and harden IPC ([da9eace](https://github.com/itsemon245/paw/commit/da9eace54751806abbf2a693f0ad3ce4cf83f4ca))
* **daemon:** redact IPC titles, deliver full replies, clear approvals ([b7c410a](https://github.com/itsemon245/paw/commit/b7c410a24df7393a2dbf05c6cc906258618116f1))
* holistic post-merge security, timeout, cancellation, and OOM hardening ([ed10a91](https://github.com/itsemon245/paw/commit/ed10a91f502ed59baf14cb73caa620a9c8c1ca70))
* **plugins:** isolate worktree-runner env, bound HTTP feeds/Slack, and add Socket Mode timeout ([5245f73](https://github.com/itsemon245/paw/commit/5245f73da85047cc41c38b39f32ce7a0c8855c5e))
* **runtime:** persist redacted final replies for text-only jobs ([b91acc8](https://github.com/itsemon245/paw/commit/b91acc875476faa6235951ba80ca395453b49edd))
* **worktree:** handle missing remote branches and non-conflict merges ([43b231e](https://github.com/itsemon245/paw/commit/43b231e8a976a7cbe9cab0fc577e00e480c06fd6))


### Documentation

* add user guides, update README, and fix config.example.toml ([1f6fd43](https://github.com/itsemon245/paw/commit/1f6fd4373d9a0bd16ed6e2dcf2d084a1c8975470))
* initialize paw vision, immediate goal, spec, roadmap, and checklist ([64f942a](https://github.com/itsemon245/paw/commit/64f942ab1f04ba56a15a051f2242ccfa16434b9d))
* lock v0.1 choices for multi-surface hub, agy/claude backends, and host-agnostic deploy ([0d1c7a6](https://github.com/itsemon245/paw/commit/0d1c7a68e9ff053728e8c6ac6b0746423e608686))
* mark Phase 2 memory items complete in checklist and spec ([39544ee](https://github.com/itsemon245/paw/commit/39544eeb5b319be235b0ba8a1509d7a8fd34fd06))
* update checklist, example config, and workspace map for channels and MCP servers ([11a3b16](https://github.com/itsemon245/paw/commit/11a3b16a7e5b599b955ec1b94b1210e634c9c1c5))
* update checklist, roadmap, and spec for Milestone 1.4 ([e452dba](https://github.com/itsemon245/paw/commit/e452dba208e581bcc0c2f7fc45824e9853214080))
* update checklist, spec, roadmap, and example config for 1.3 ([fa621e3](https://github.com/itsemon245/paw/commit/fa621e3034d140cf022721bf78f35ee127280779))
* update roadmap, spec, immediate goal, and checklist for M1.2 completion ([803a359](https://github.com/itsemon245/paw/commit/803a3591aead8533bef28a5f7e9e9093b6333181))
* update spec, checklist, and example config for gateway and paw-node ([4b8be4a](https://github.com/itsemon245/paw/commit/4b8be4a899112b6755b0259f4e37036542adb770))
