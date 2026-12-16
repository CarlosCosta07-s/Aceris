# Proveniência de código — Azahar

Este registro identifica, de forma explícita, cada componente do Aceris transposto ou adaptado do Azahar. Atualize este arquivo na mesma alteração que introduzir código derivado.

**Projeto de referência:** https://github.com/azahar-emu/azahar  
**Licença declarada na raiz consultada:** GPL-3.0 (GPL-3.0-or-later para o Aceris). A release 2127.0 informa a mudança para GPLv3+ e exige que downstreams expostos ao código cumpram os termos.  
**Revisão de referência inicial:** branch `master`, consultada em 08/12/2026. Cada transposição futura deve fixar um SHA de commit; não basta registrar `master`.

## Convenção obrigatória nos arquivos Rust

```rust
// DERIVED FROM AZAHAR
// Upstream: https://github.com/azahar-emu/azahar/blob/<commit>/<path>
// Upstream commit: <full SHA>
// Upstream file license: <SPDX identifier>
// Ported on: YYYY-MM-DD
// Aceris changes: <summary>
// See docs/AZAHAR_PROVENANCE.md for details.
```

Para trechos parciais, delimite o bloco e mantenha o cabeçalho original aplicável. Não atribua ao Azahar código que foi escrito independentemente.

## Ledger de transposições

| Aceris path / módulo | Azahar path | Commit upstream | Licença do arquivo | Tipo | Testes / validação | Estado |
|---|---|---|---|---|---|---|
| `crates/aceris-core/src/gpu/pica200.rs` — PICA IRQ startup defaults | `src/video_core/pica/pica_core.cpp` (`PicaCore::InitializeRegs`) and `src/video_core/pica/regs_internal.h` | `ad8526c4cfba63ec0aa69b14fc08a6b667417b09` | GPL-3.0-or-later | AZAHAR-DERIVED (three initialization values; offsets cross-checked against `regs_internal.h`) | Reset/default regression test added; CI not yet run in this session | Integrated; IRQ request side effects remain separate work |
| `crates/aceris-core/src/gpu/pica200.rs`, `crates/aceris-core/src/system.rs` — IRQ_REQUEST byte comparison, P3D event and IRQ_AUTOSTOP | `src/video_core/pica/pica_core.cpp` (`PicaCore::HandleSpecialReg`, `PicaCore::WriteInternalReg`) | `50e23483c5a5a0d23e3814064ab63fd7e002be62` | GPL-3.0-or-later | AZAHAR-DERIVED (register side effect and byte-lane comparison; Rust records P3D pending and routes via GSP) | PICA tests cover match/no-match/autostop disabled/enabled; GSP guest-driven integration test added; CI pending | Integrated in `main`; CI not yet verified |
| `crates/aceris-core/src/storage.rs` — guest path validation/normalization in `Storage::resolve` | `src/core/file_sys/path_parser.cpp` (`PathParser::PathParser`, `BuildHostPath`) | `56bf53da3cc991018243fbb22be0dc356333c708` | GPL-2.0-or-later | AZAHAR-DERIVED (absolute-path requirement, host-invalid character rejection, dot-segment validation, in-root parent traversal only when the traversed host directory exists, and root-escape guard; implemented in Rust) | Added tests for relative paths, invalid host characters, in-root `..` normalization and attempts to escape root; CI pending | Integrated in `main`; awaiting CI validation |
| `crates/aceris-core/src/dsp.rs` — per-voice, per-mixer linear gain ramps over one 160-sample frame | `src/audio_core/hle/source.cpp` (`Source::ParseConfig`, `Source::MixInto`) | `56bf53da3cc991018243fbb22be0dc356333c708` | GPL-2.0-or-later | AZAHAR-DERIVED behavior (gain transition semantics re-expressed in Rust-owned state and mixer loop; no C++ implementation added) | Added sample-0/midpoint/final-sample and disabled-voice ramp-reset tests; CI pending | Integrated in `main`; awaiting CI validation |
| `crates/aceris-core/src/ir_rst.rs`, `crates/aceris-core/src/system.rs` — `ir:rst` pad ring (ZL/ZR/C-stick entries, additions/removals, index and timestamp rules, C-stick direction sectors) | `src/core/hle/service/ir/ir_rst.cpp` (`IR_RST::UpdateCallback`, `Initialize`, `Shutdown`) and `src/core/hle/service/hid/hid.cpp` (`GetStickDirectionState`) | `92a91c5e626727baf4351aba2b0443c49d9ba046` | GPL-2.0-or-later | AZAHAR-DERIVED (ring/delta logic re-expressed in Rust; scheduling, serialization and movie hooks not ported; raw C-stick mode not implemented, as upstream) | Unit tests for ring, deltas, sectors, clamping and wrap; System test for GetHandles/Initialize/Shutdown; CI pending | Integrated; updates once per frame, not on `update_period` |

| `crates/aceris-core/src/dsp.rs` — conversão float→Q15, multiplicação Q15, wrap de 24 bits e etapa final do mixer de três buses | `src/audio_core/hle/common.h` (`FloatToFixed`, `MulQ15`, `Wrap24`, `Saturate16`) e `src/audio_core/hle/mixers.cpp` (`VolumeToFixed`, `FinalSample`, acumulação e downmix) | `4d6b45fe2417ea96309802938b732607e2798296` | GPL-3.0-or-later | AZAHAR-DERIVED (algoritmos adaptados para Rust e encaixados no mixer de três buses já existente; não inclui ainda soft clip, rear ratio configurável, reverb nem o pipeline integral de AUX do upstream) | `azahar_fixed_point_mixer_helpers_match_reference_vectors` mais regressões do mixer; CI do commit de integração pendente | Port parcial integrado em `main`; aguardando CI e comparação de áudio |

| `crates/aceris-core/src/dsp/polyphase.rs`, `crates/aceris-core/src/dsp.rs` — tabelas de interpolação polifásica (3×128 fases, 4 taps Q15), seleção de modo/tabela, histórico por voz, interpolação polifásica/linear/zero-order e conversão guest de taxa para passo fixo 8.24 | `src/audio_core/polyphase_tables.h`, `src/audio_core/interpolate.cpp`, `src/audio_core/interpolate.h`, `src/audio_core/hle/source.cpp`, `src/audio_core/hle/shared_memory.h` | `1235cd4ed8be1f6bb6cc73292ecbe2c0c0c7f6a8` | GPL-3.0-or-later | AZAHAR-DERIVED (tabelas e aritmética adaptadas para Rust; `None`/linear/polifásico ligados ao modo e à tabela configurados pelo guest; bordas entre buffers ainda parciais) | Testes de vetores de coeficientes, seleção das três tabelas, saturação/índice inválido, configuração guest e integração da voz adicionados; CI pendente | Integrado em `main`; validação automatizada pendente, sem confirmação acústica em hardware |

| `crates/aceris-core/src/dsp.rs` — conversão da taxa guest para passo unsigned 8.24, com pausa somente em +0.0 | `src/audio_core/interpolate.cpp` (`RateToStep`) | `1235cd4ed8be1f6bb6cc73292ecbe2c0c0c7f6a8` | GPL-3.0-or-later | AZAHAR-DERIVED (conversão IEEE-754 por bits e regra de passo mínimo adaptadas para Rust) | Testes de 0, 0.5, 1, 2, 8, valores negativos, NaN/Inf, wrap e -0.0; CI pendente | Integrado em `main`; validação CI pendente |
| `crates/aceris-core/src/dsp.rs` — dirty bit `partial_embedded_buffer_dirty`: limite lógico do buffer atual e flag de loop, respeitando buffer id e limite já decodificado | `src/audio_core/hle/source.cpp` (`Source::ParseConfig`) e `src/audio_core/hle/shared_memory.h` (`SourceConfiguration::Configuration`) | `56bf53da3cc991018243fbb22be0dc356333c708` | GPL-2.0-or-later | AZAHAR-DERIVED (atualização parcial em Rust; extensão além dos dados já decodificados é limitada por segurança) | Testes de integração guest-visible, id incompatível, truncagem no fim e limite de leitura; CI pendente | Integrado parcialmente em `main`; extensão do buffer não implementada |
| `crates/aceris-core/src/gpu/texture.rs` — decodificação de canais de `RGB8` (BGR em memória), `HILO8` (HI→R/LO→G), `IA8` (A no byte 0/I no byte 1), `A8` e `A4` (RGB zero, alfa no texel) | `src/video_core/texture/texture_decode.cpp` (`LookupTexelInTile`) e `src/common/color.h` (`DecodeRGB8`, `DecodeRG8`, `DecodeIA8`, `DecodeA8`) | `4a752e92ea2629f92fe3ce733ea5dbeb3d60331d` | `texture_decode.cpp`: GPL-2.0-or-later; `color.h`: GPL-3.0-or-later | AZAHAR-DERIVED (layouts de canais e semântica alpha-only reimplementados em Rust; sem copiar o decodificador C++ integral) | Regressões assimétricas para RGB8/HILO8/IA8/A8 e teste de amostragem A4; CI de integração pendente e sem comparação em hardware | Integrado em `main`; aguardando CI e comparação em hardware |
| `crates/aceris-core/src/gpu/fragment_rasterizer.rs` — wrap horizontal/vertical e teste de scissor do PICA200 em coordenadas 12.4: wrap 10-bit sobre subpixels inteiros, teste da ordem vertical após wrap e scissor half-open no centro do pixel já convertido para framebuffer | `src/video_core/renderer_software/sw_clipper.h` (`Fix12P4::FromFloat24`), `src/video_core/renderer_software/sw_clipper.cpp` (`SignedArea`) e `src/video_core/renderer_software/sw_rasterizer.cpp` (winding/culling, wrap, limites e scissor em 12.4) | `4a752e92ea2629f92fe3ce733ea5dbeb3d60331d` | `sw_clipper.h` e `sw_rasterizer.cpp`: GPL-3.0-or-later; `sw_clipper.cpp`: GPL-2.0-or-later | AZAHAR-DERIVED (aritmética adaptada para `i64`; usa posições quantizadas antes do modulo, preserva top-left independente e não importa bias PSP incerto) | Testes de áreas 12.4, orientação/culling, triângulo degenerado, bounds negativos, wrap vertical em subpixel e scissor inclusive/flip; CI deste commit pendente e sem comparação em hardware | Integrado em `main`; validação automatizada pendente |

## Registro de pesquisa inicial

- Repositório Azahar: https://github.com/azahar-emu/azahar
- Licença raiz observada: GPL-3.0.
- Release 2127.0: registra a mudança de GPLv2+ para GPLv3+ e orienta projetos downstream a atualizar metadados e cumprir os termos: https://github.com/azahar-emu/azahar/releases
- A licença de cada arquivo e de cada dependência ainda deve ser verificada individualmente antes de transpor código.

