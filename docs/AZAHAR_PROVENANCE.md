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
| `crates/aceris-core/src/gpu/texture.rs` — decodificação de canais de `RGB8` (BGR em memória), `HILO8` (HI→R/LO→G), `IA8` (A no byte 0/I no byte 1), `A8`/`A4` (RGB zero, alfa isolado) e decodificação de tiles parciais de mip 4×4 com leitura exata do footprint Morton/ETC | `src/video_core/texture/texture_decode.cpp` (`LookupTexture`, `LookupTexelInTile`) e `src/common/color.h` (`DecodeRGB8`, `DecodeRG8`, `DecodeIA8`, `DecodeA8`) | `4a752e92ea2629f92fe3ce733ea5dbeb3d60331d` | `texture_decode.cpp`: GPL-2.0-or-later; `color.h`: GPL-3.0-or-later | AZAHAR-DERIVED (layouts e endereçamento/decodificação do tile reimplementados em Rust; leitura parcial limitada à extensão real do mip e às grades de blocos ETC) | Testes com bytes assimétricos para RGB8/HILO8/IA8/A8, A4 alpha-only e footprint exato de tiles 4×4 I8/ETC1/ETC1A4; CI pendente, sem comparação em hardware | Integrado em `main`; aguardando CI e comparação em hardware |
| `crates/aceris-core/src/gpu/texture.rs` — limite superior da cadeia de mipmaps de cubemap a oito níveis (índices 0–7), mantendo a resolução mínima 4×4 quando alcançável | `src/video_core/rasterizer_cache/surface_params.h` (`MAX_PICA_LEVELS = 8`), `src/video_core/rasterizer_cache/surface_params.cpp` (`CalculateMipLevelOffsets`) e `src/video_core/renderer_opengl/gl_rasterizer.cpp` (`levels = lod.max_level + 1`) | `4a752e92ea2629f92fe3ce733ea5dbeb3d60331d` | Arquivos citados: GPL-3.0-or-later | AZAHAR-DERIVED (limite de níveis adaptado para impedir selecionar níveis fora da capacidade da estrutura de superfícies; Rust mantém a seleção dentro de 0..=7) | Regressão para 1024×1024 (nível máximo 7/8×8) e 512×512 (nível 7/4×4); CI e comparação em hardware pendentes | Integrado em `main`; aguardando CI e comparação em hardware |
| `crates/aceris-core/src/gpu/texture.rs` — adicionar o bias guest ao LOD, limitar o resultado por `min_level`/`max_level` e pelos níveis realmente disponíveis antes de escolher magnificação ou minificação | `src/video_core/pica/regs_texturing.h` (campos PICA `bias`, `min_level`, `max_level`) e `src/video_core/renderer_opengl/gl_texture_runtime.cpp` (`GL_TEXTURE_MIN_LOD`/`GL_TEXTURE_MAX_LOD`) | `4a752e92ea2629f92fe3ce733ea5dbeb3d60331d` | Arquivos Azahar citados: GPL-3.0-or-later; especificação OpenGL 2.0, §3.8.8 (fonte normativa externa) | Comportamento de sampler compatível com o mapeamento Azahar/OpenGL; o LOD clamp antecede a seleção MAG/MIN conforme a especificação | Regressões: LOD negativo com `min_level=1` escolhe o nível 1; LOD positivo com `max_level=0` usa magnificação; CI pendente e sem comparação em hardware | Integrado em `main`; aguardando CI e comparação em hardware |
| `crates/aceris-core/src/gpu/texture.rs`, `crates/aceris-core/src/gpu/fragment_pipeline.rs` — cubemap LOD calculado nas coordenadas 2D projetadas do vetor `(u,v,w)`, mantendo a face escolhida pelo fragmento atual ao projetar os vizinhos de tela | `src/video_core/renderer_software/sw_clipper.cpp` (`ConvertCubeCoord`) e `src/video_core/renderer_software/sw_rasterizer.cpp` (conversão de direção antes da busca de textura) | `4a752e92ea2629f92fe3ce733ea5dbeb3d60331d` | `sw_clipper.cpp`: GPL-2.0-or-later; `sw_rasterizer.cpp`: GPL-3.0-or-later | AZAHAR-DERIVED (mapeamento major-axis reexpresso em Rust); Aceris acrescenta cálculo de gradientes por face fixa porque o sampler software calcula o LOD manualmente | Testes de equivalência nas seis faces e regressão em que `w` altera UV projetada mesmo com `u/v` iguais; CI pendente e sem comparação em hardware | Integrado em `main`; aguardando CI e comparação em hardware |
| `crates/aceris-core/src/gpu/fragment_rasterizer.rs` — wrap horizontal/vertical e teste de scissor do PICA200 em coordenadas 12.4: wrap 10-bit sobre subpixels inteiros, teste da ordem vertical após wrap e scissor half-open no centro do pixel já convertido para framebuffer | `src/video_core/renderer_software/sw_clipper.h` (`Fix12P4::FromFloat24`), `src/video_core/renderer_software/sw_clipper.cpp` (`SignedArea`) e `src/video_core/renderer_software/sw_rasterizer.cpp` (winding/culling, wrap, limites e scissor em 12.4) | `4a752e92ea2629f92fe3ce733ea5dbeb3d60331d` | `sw_clipper.h` e `sw_rasterizer.cpp`: GPL-3.0-or-later; `sw_clipper.cpp`: GPL-2.0-or-later | AZAHAR-DERIVED (aritmética adaptada para `i64`; usa posições quantizadas antes do modulo, preserva top-left independente e não importa bias PSP incerto) | Testes de áreas 12.4, orientação/culling, triângulo degenerado, bounds negativos, wrap vertical em subpixel e scissor inclusive/flip; CI deste commit pendente e sem comparação em hardware | Integrado em `main`; validação automatizada pendente |

| `crates/aceris-core/src/gpu/fragment_rasterizer.rs` — ordem dos sete planos de clipping homogêneo PICA200 e percurso das arestas `v[i] → v[i+1]`, mantendo o primeiro vértice como âncora do polígono e da triangulação em leque | `src/video_core/renderer_software/sw_rasterizer.cpp` (`RasterizerSoftware::AddTriangle`, `clipping_edges` e lambda `clip`) | `4a752e92ea2629f92fe3ce733ea5dbeb3d60331d` | GPL-3.0-or-later | AZAHAR-DERIVED (a sequência dos planos e a ordem de saída são reproduzidas em Rust; a implementação Sutherland–Hodgman permanece própria) | `pica_clip_planes_follow_azahar_order`, `pica_clip_polygon_preserves_azahar_edge_traversal_order` e `custom_pica_clip_polygon_preserves_azahar_edge_traversal_order`; CI pendente e sem comparação em hardware | Integrado em `main`; aguardando validação automatizada |
| `crates/aceris-core/src/gpu/fragment_rasterizer.rs` — alinhamento do hemisfério dos quaternions dos três vértices antes do clipping, para evitar que rotações equivalentes `q` e `-q` se cancelem durante interpolação linear | `src/video_core/renderer_software/sw_clipper.cpp` (`FlipQuaternionIfOpposite`) chamado por `src/video_core/renderer_software/sw_rasterizer.cpp` (`AddTriangle`) | `4a752e92ea2629f92fe3ce733ea5dbeb3d60331d` | `sw_clipper.cpp`: GPL-2.0-or-later; `sw_rasterizer.cpp`: GPL-3.0-or-later | AZAHAR-DERIVED (teste do produto escalar e inversão do quaternion reexpressos em Rust; apenas os vértices 1 e 2 são alinhados ao primeiro) | Regressão verifica o cancelamento de `q`/`-q`, a interpolação após alinhamento e o caso ortogonal de produto escalar zero; CI da revisão ainda pendente | Integrado em `main`; aguardando CI e comparação em hardware |

## Referência arquitetural para o pacote de draw (17/12/2026)

| Aceris path | Azahar path | Commit upstream | Licença do arquivo | Tipo | Escopo |
|---|---|---|---|---|---|
| `crates/aceris-core/src/gpu/render_packet.rs`, `fragment_render.rs` | `src/video_core/renderer_opengl/gl_rasterizer.h` | `4a752e92ea2629f92fe3ce733ea5dbeb3d60331d` | GPL-3.0-or-later | ARCHITECTURE-REFERENCE-ONLY | Estudada a separação entre captura/sincronização de estado, binding de texturas, seleção de shaders e execução do draw. A estrutura Rust do Aceris foi escrita independentemente. |
| `crates/aceris-core/src/gpu/render_packet.rs` | `src/video_core/renderer_vulkan/vk_graphics_pipeline.h` | `4a752e92ea2629f92fe3ce733ea5dbeb3d60331d` | GPL-3.0-or-later | ARCHITECTURE-REFERENCE-ONLY | Estudada a separação entre estado estático de pipeline, layout de vértices, attachments, depth/stencil e blending. Nenhum tipo, código ou layout C++ foi transplantado. |

O pacote `PicaRenderDrawPacket` é código original Aceris em Rust. As fontes GPL acima foram consultadas para compreender a arquitetura, não copiadas ou adaptadas linha a linha. Nenhuma licença GPL foi adicionada ao arquivo Rust por esta referência arquitetural. Qualquer futura transposição de algoritmos ou código deve ser classificada separadamente, fixar a revisão, verificar a licença do arquivo e atualizar este ledger antes de integrar.

## Registro de pesquisa inicial

- Repositório Azahar: https://github.com/azahar-emu/azahar
- Licença raiz observada: GPL-3.0.
- Release 2127.0: registra a mudança de GPLv2+ para GPLv3+ e orienta projetos downstream a atualizar metadados e cumprir os termos: https://github.com/azahar-emu/azahar/releases
- A licença de cada arquivo e de cada dependência ainda deve ser verificada individualmente antes de transpor código.


## Integrações adicionais de semântica PICA200 — 18/12/2026

As linhas abaixo registram transposições pontuais para alinhar os contratos guest do Aceris ao comportamento já implementado no Azahar. Elas não representam a importação integral do rasterizador acelerado.

| Aceris path | Azahar path | Commit upstream | Licença do arquivo | Tipo | Testes / validação | Estado |
|---|---|---|---|---|---|---|
| `crates/aceris-core/src/gpu/pica200.rs` — índice de uniforms float VSH/GSH com 7 bits e regra de não avançar quando o índice está fora do banco de 96 vetores | `src/video_core/pica/regs_shader.h` (`ShaderRegs::uniform_setup.index`) e `src/video_core/pica/shader_setup.cpp` (`ShaderSetup::WriteUniformFloatReg`) | `9103e90217ea1ca7252dd03e2cc73d366fe0c91f` | GPL-2.0-or-later (ambos os arquivos) | AZAHAR-DERIVED — regra de campo e avanço adaptados ao FIFO de registros Rust já existente; VSH/GSH mantêm seus bancos e contratos atuais | `vertex_shader_uniform_index_is_seven_bits_and_invalid_index_does_not_advance`, `geometry_shader_uniform_index_uses_the_same_seven_bit_bounds` e regressão VSH de índice fora da faixa. CI pendente; sem validação em hardware | Integrado na `main`; aguardando CI |
| `crates/aceris-core/src/gpu/fragment_pipeline.rs` — valor absoluto e saturação da cor do vertex shader antes da interpolação | `src/video_core/pica/output_vertex.cpp` (`OutputVertex::OutputVertex`) | `9103e90217ea1ca7252dd03e2cc73d366fe0c91f` | GPL-2.0-or-later | AZAHAR-DERIVED — regra de cor aplicada na fronteira Aceris entre semantic output map e fragment varyings; a cor de fallback de frontend permanece inalterada | `pica_vertex_color_is_absolute_and_saturated_before_interpolation` e `missing_pica_vertex_color_keeps_the_frontend_default`. CI pendente; sem comparação em hardware | Integrado na `main`; aguardando CI |
| `crates/aceris-core/src/gpu/output_map.rs` — adaptação do output-map legado para usar a mesma regra de abs+saturação de cor, inclusive NaN, antes de quantizar RGBA8 | `src/video_core/pica/output_vertex.cpp` (`OutputVertex::OutputVertex`) | `9103e90217ea1ca7252dd03e2cc73d366fe0c91f` | GPL-2.0-or-later | AZAHAR-DERIVED — mantém o adaptador legado coerente com o novo fragment path; NaN satura para 1.0 pela semântica do comparador | Teste `geometry_vertex_color_is_clamped_rounded_and_defaulted` atualizado. CI ainda pendente; sem comparação em hardware | Integrado na `main`; aguardando CI |



## Importações adicionais — PICA imediato (18/12/2026)


| `crates/aceris-core/src/gpu/fixed_attribute.rs`, `crates/aceris-core/src/gpu/pica200.rs` — FIFO de três words float24, commit atômico de atributos default, avanço do índice após vetor completo e agrupamento de atributos imediatos até `MAX_INPUT_ATTRIBS` | `src/video_core/pica/packed_attribute.h` (`PackedAttribute::Push/Reset/Get/AsFloat24`), `src/video_core/pica/pica_core.cpp` (`SubmitImmediate`) e `src/video_core/pica/pica_core.h` (`ImmediateModeState`) | `9103e90217ea1ca7252dd03e2cc73d366fe0c91f` | `packed_attribute.h`: GPL-2.0-or-later; `pica_core.cpp` e `pica_core.h`: GPL-3.0-or-later | AZAHAR-DERIVED — algoritmo FIFO e ordem de montagem reexpressos em Rust; Aceris limita a fila de vértices pendentes a 4096 e expõe o consumidor por `take_immediate_vertices` | Testes de triplet incompleto/reset, commit de atributo default e montagem de vértice imediato com 2 atributos; CI pendente; não executa VSH/GSH nem rasteriza o vértice | Integrado parcialmente na `main`; caminho de shader/geometry/rasterização imediata permanece pendente |
| `crates/aceris-core/src/gpu/draw_exec.rs` — `Pica200::shade_immediate_vertices`: associa cada atributo imediato ao registrador de shader pela permutação VSH, executa o vertex shader por vértice e monta triângulos pela topologia de `GPUREG_PRIMITIVE_CONFIG` | `src/video_core/pica/pica_core.cpp` (`PicaCore::DrawImmediate`) | `9103e90217ea1ca7252dd03e2cc73d366fe0c91f` | GPL-3.0-or-later | AZAHAR-DERIVED — fluxo de vértice imediato reexpresso em Rust sobre os tipos do Aceris. Diferenças conhecidas: strip/fan reiniciam a cada lote (Azahar mantém o montador entre vértices); topologia GeometryPrimitive é rejeitada; atributo não enviado fica em zero (Azahar reutilizaria o valor do vértice anterior) | 9 testes em `draw_exec.rs`: lista, permutação, dois atributos, strip/fan, resto incompleto, lote vazio, geometria rejeitada, registrador duplicado e falha com índice do vértice. Suíte do `aceris-core` verde (2194 testes) em 19/12/2026; sem comparação em hardware nem com o Azahar em execução | Integrado na `main`; CI pendente. Ligado ao `PicaFragmentRenderSession` na etapa seguinte (ver AI_HANDOFF) |


## Inclusão do núcleo C++ complementar via Azahar-RF (20/12/2026)

| Aceris path | Fonte | Revisão fixada | Licença declarada | Tipo | Escopo |
|---|---|---|---|---|---|
| vendor/azahar-rf | https://github.com/rfandango/azahar-rf | c6b535df8e9e157a91fa0f82ff7ab5872749cd73 (experimental) | GPL-3.0 | PINNED-SUBMODULE / SEPARATE ENGINE | Repositório completo incluído como submódulo Git, preservando histórico, avisos e licença originais. O Aceris não copia manualmente os arquivos C++. O alvo azahar_libretro é construído como biblioteca compartilhada e carregado pelo crate aceris-azahar-bridge através do ABI Libretro. |

A revisão fixada foi a ponta da branch experimental consultada em 20/12/2026. O README do upstream declara o fork experimental e direcionado a dispositivos Android com GPU Qualcomm Adreno. A primeira integração Aceris solicita o renderer de software ao desativar OpenGL e Vulkan no build; isso permite testar a fronteira Libretro sem depender de contexto gráfico compartilhado. Não representa a integração final de renderização acelerada, nem demonstra suporte a GPUs não-Adreno.

A árvore C++ permanece separada da árvore Rust. A ponte troca somente caminhos, entrada, quadros de vídeo, áudio e mensagens pelo contrato C Libretro. O núcleo C++ mantém Core::System como singleton; portanto, há apenas uma instância Azahar ativa por processo. A inclusão do submódulo não comprova compilação, compatibilidade de jogos ou conclusão do produto. O executável de sondagem desktop é a primeira ferramenta de validação; seleção do backend na interface normal, empacotamento Android, CI e testes em hardware físico continuam pendentes.


## Diretriz de integração aditiva (20/12/2026)

Diretriz atual do mantenedor: o código e a arquitetura existentes do Aceris devem ser preservados. O Azahar-RF é a referência para identificar e acrescentar funcionalidades que ainda faltam; não é autorização para substituir o executor Rust, reescrever módulos existentes ou remover implementações próprias que já funcionam.

A integração pode ser feita na linguagem mais adequada ao componente. Quando fizer sentido portar comportamento para Rust, a implementação deve ser independente e manter os contratos atuais. Quando um subsistema C++ precisar permanecer em C++, a integração deve ocorrer por uma interface estável, como a ABI/ponte já existente. O submódulo `vendor/azahar-rf` continua fixado em `c6b535df8e9e157a91fa0f82ff7ab5872749cd73` como fonte de referência/build, e a ponte Libretro continua sendo uma integração disponível, não uma fusão concluída do runtime.

Cada acréscimo deve ser isolado, testado contra os caminhos já existentes e registrado nesta auditoria com commit de referência, arquivos envolvidos e licença aplicável. Nenhuma implementação existente deve ser apagada apenas para fazer o novo componente caber.


## Patches de compilação locais (20/12/2026)

O submódulo permanece fixado em `c6b535df8e9e157a91fa0f82ff7ab5872749cd73`. `tools/patch_azahar_rf.py` aplica, somente no working tree do build, correções de compatibilidade a `src/common/error.cpp` (seleção da assinatura Android `strerror_r`) e `src/video_core/pica/program_analysis.cpp` (conversão explícita dos quatro campos `nihstro::BitField`). Os cabeçalhos e termos de licença upstream continuam aplicáveis. A origem e a motivação estão em `docs/AZAHAR_PATCHES.md`.


## Segunda rodada de patches locais (20/12/2026)

Além dos ajustes anteriores, `tools/patch_azahar_rf.py` renomeia o membro de página do run-ahead para evitar a macro Bionic `PAGE_SIZE` e protege a chamada NCE em `core.cpp` com `CITRA_NCE`. A compilação de ambos os alvos deve ser repetida para validar as alterações.


## Política de unidades de textura PICA (20/12/2026)

**Referência funcional:** `rfandango/azahar-rf`, commit `1fcb439caad6d51df6940893b5ad76e83f435228`, alteração `video_core/pica/texture_usage_policy.h` e usos associados no renderer.

**Implementação Aceris:** `crates/aceris-core/src/gpu/texture_usage.rs`, `texture.rs` e `fragment_pipeline.rs`. A política foi reimplementada em Rust, sem copiar o fonte C++. Ela determina o conjunto de unidades 0–2 lidas por TEV e pelos seletores de bump/shadow da iluminação; considera somente os operandos efetivamente consumidos por cada operação; intersecta as referências com o enable mask do hardware; e evita decodificar descritores habilitados, mas não utilizados. A unidade 0 com tipo Disabled também é excluída. O gerador procedural Texture3 mantém seu caminho separado.

**Regressão coberta:** operandos excedentes de operações Replace/Modulate não ativam falsamente uma unidade; operações de três operandos consultam o terceiro source; unidades desabilitadas não são amostradas; e um descritor habilitado com dimensões inválidas não interrompe um draw quando não é referenciado. Testes de integração verificam que os seletores de bump mapping e shadow mantêm ativa a unidade que a iluminação realmente utiliza.


## GSP SetLcdForceBlack — complemento de apresentação (22/12/2026)

| Aceris path | Fonte | Revisão fixada | Licença do arquivo | Tipo | Escopo / validação |
|---|---|---|---|---|---|
| `crates/aceris-core/src/system.rs` — estado do comando `SetLcdForceBlack` (0x0B), preenchimento opaco das três superfícies LCD depois do scanout e da cópia de frames Azahar | `src/core/hle/service/gsp/gsp_gpu.cpp` (`GSP_GPU::SetLcdForceBlack`) | `c6b535df8e9e157a91fa0f82ff7ab5872749cd73` | GPL-3.0-or-later | AZAHAR-DERIVED behavior re-expressed in Rust; the Aceris implementation applies the toggle at the shared output boundary rather than adding the upstream PICA ColorFill state | Teste cobre Top Left, Top Right, Bottom, frames subsequentes e desativação. CI e validação em hardware pendentes. O gate de propriedade de `ResetGpuCore` foi acrescentado em 23/12/2026 e é rastreado separadamente; o caminho de saída LCD continua distinto do estado PICA ColorFill upstream. |


## GSP ImportDisplayCaptureInfo — cache de descritores e VBlank (22/12/2026)

| Aceris path | Fonte | Revisão fixada | Licença do arquivo | Tipo | Escopo / validação |
|---|---|---|---|---|---|
| `crates/aceris-core/src/system.rs` — cache top/bottom de metadados GSP, leitura do anel de duas entradas por cliente, seleção `index & 1`, limpeza seletiva de `NEW_DATA`, resposta IPC de `ImportDisplayCaptureInfo` (0x18) e aplicação de `force_buffer_swap` no próximo VBlank | `src/core/hle/service/gsp/gsp_gpu.cpp` (`GSP_GPU::GetFrameBufferInfo`, `GSP_GPU::GetFrameBufferUpdate`, `GSP_GPU::ImportDisplayCaptureInfo`, caminho PDC0/PDC1 de `ProcessPendingInterrupt`) e `src/core/hle/service/gsp/gsp_gpu.h` (`FrameBufferInfo`, `FrameBufferUpdate`) | `c6b535df8e9e157a91fa0f82ff7ab5872749cd73` | `gsp_gpu.cpp/.h`: GPL-3.0-or-later | AZAHAR-DERIVED behavior re-expressed in Rust. O Aceris mantém estruturas próprias, preserva endereços guest no retorno e faz tradução/validação física apenas ao aplicar o framebuffer LCD. | Teste cobre cliente proprietário, slots top/bottom, campos retornados, preservação dos bits não relacionados, cache sem dirty, atualização parcial, VBlank e cache após liberação do direito. CI e validação física pendentes. |

## IR:USER — respostas offline para SendIrNop e ReleaseReceivedData (23/12/2026)

| Aceris path | Fonte consultada | Revisão | Licença do arquivo | Tipo | Escopo / validação |
|---|---|---|---|---|---|
| `crates/aceris-core/src/system.rs` — `dispatch_ir_user_request`, resultados `RESULT_IR_INVALID_STATE` e `RESULT_IR_NO_DATA` | `src/core/hle/service/ir/ir_user.cpp` (`IR_USER::SendIrNop`, `IR_USER::ReleaseReceivedData`) | Azahar-RF `c6b535df8e9e157a91fa0f82ff7ab5872749cd73` | GPL-2.0-or-later (cabeçalho de `ir_user.cpp`) | AZAHAR-DERIVED behavior re-expressed in Rust; nenhum trecho C++ foi copiado | `SendIrNop` valida o tamanho e a tradução do static buffer e devolve o erro de estado inválido quando não há periférico. `ReleaseReceivedData(0)` é um no-op válido; contagem positiva retorna NoData porque o receive queue permanece vazio no perfil offline. Testes IPC guest-visible acrescentados ao teste `ir_user_initializes_its_header_and_never_connects_a_device`. |

**Limites mantidos:** `InitializeIrNop` continua sem implementação na revisão de referência; envio/recepção de pacotes reais, `ReceiveIrnop`, filas com payload, ExtraHID/Circle Pad Pro e temporização por dispositivo continuam fora deste complemento. A função IR permanece classificada como suporte offline parcial. CI e teste em hardware ainda precisam ser concluídos.


## GSP ResetGpuCore e Save/RestoreVramSysArea (23/12/2026)

| Aceris path | Fonte consultada | Revisão | Licença do arquivo | Tipo | Escopo / validação |
|---|---|---|---|---|---|
| `crates/aceris-core/src/system.rs` — `dispatch_gsp_register_request`, `reset_gsp_gpu_core` | `src/core/hle/service/gsp/gsp_gpu.cpp` (`GSP_GPU::ResetGpuCore`, `GSP_GPU::DoResetGpuCore`) | Azahar-RF `c6b535df8e9e157a91fa0f82ff7ab5872749cd73` | GPL-3.0-or-later | AZAHAR-DERIVED behavior re-expressed in Rust | Exige o direito de renderização e ativa LCD preto + reapply dos dois framebuffers. O upstream deixa o reset de baixo nível da PICA como TODO; Aceris não limpa registradores PICA nem VRAM neste comando. Teste IPC cobre a rejeição sem direito; teste funcional físico pendente. |
| `crates/aceris-core/src/system.rs` — `GspVramSysAreaBackup`, `save_gsp_vram_sys_area`, `restore_gsp_vram_sys_area` | `src/core/hle/service/gsp/gsp_gpu.cpp/.h` (`SaveVramSysArea`, `RestoreVramSysArea`, `VramBackupHandler`, `RelayEventQueueFlags`, `mask_per_bank`) | Azahar-RF `c6b535df8e9e157a91fa0f82ff7ab5872749cd73` | GPL-3.0-or-later | AZAHAR-DERIVED bank masks, two-stage ordering and framebuffer save-area behavior re-expressed in Rust; nenhum trecho C++ foi copiado | Exige relay flag bit 0; salva/restaura bancos VRAM de 0x80000 bytes com máscaras 1/2; copia framebuffers Top/Bottom para as áreas reservadas e restaura os metadados. Testes verificam bytes copiados, máscaras em duas fases, rollback de bancos, metadados e erros de permissão. A IPC da operação agora é suspensa: a thread ARM11 fica em espera, e a resposta é escrita no TLS e a thread é acordada depois de `dispatch_frame_vblank_interrupts` aplicar ambos os painéis. Teste guest/IPC cobre espera, resposta e wake para Save e Restore. CI e hardware pendentes. |


## GSP — conclusão assíncrona de Save/Restore no VBlank (23/12/2026)

O commit `2ef07bef3ef389fbabbd771b33da22a545594ce8` acrescenta `PendingGspVramSysAreaRequest`. O dispatch valida a flag, executa a operação, coloca a thread solicitante em `Waiting` e não escreve uma resposta síncrona. Depois de `apply_gsp_capture_info_swap(Top/Bottom)` e das interrupções PDC0/PDC1 no VBlank, `wake_pending_gsp_vram_sys_area_requests` escreve a resposta de duas palavras no TLS e acorda a thread. O commit `62846c1deca91b2b69ce85f6576de80ecd4b8a65` acrescenta regressão guest/session que confirma o estado Waiting, a ausência da resposta antes do VBlank e o wake/resposta para Save e Restore.

**Limite que permanece:** ResetGpuCore continua equivalente ao comportamento observável do upstream, que deixa o reset PICA de baixo nível como TODO; e a validação em hardware/CI ainda é necessária.


## PTM/MCU RTC — padrão de LED e bateria (23/12/2026)

| Aceris path | Fonte consultada | Revisão | Licença do arquivo | Tipo | Escopo / validação |
|---|---|---|---|---|---|
| `crates/aceris-core/src/services/mcu.rs` | `src/core/hle/service/mcu/mcu_rtc.cpp` (`InfoLedHandler`, `Tick`, `TickMCULed`, interpolação RGB, bateria crítica) | Azahar `47578f8e8a46557774abd4d3b50d8b60d27ba694` | GPL-3.0-or-later | Modelo comportamental reexpressado em Rust; nenhum trecho C++ foi copiado | Implementa padrão de 32 índices RGB, header de 4 bytes, interpolação independente R/G/B, progresso do índice, repetição do último índice, estado concluído, acumulador de tempo para ticks de 512 Hz e padrão de vermelho/desligado da bateria crítica. O avanço é determinístico e usa o tempo virtual do quadro do Aceris. Testes cobrem layout 0x64, interpolação e padrão de bateria crítica. |
| `crates/aceris-core/src/system.rs` — campos `mcu_rtc`/`battery_state`, `dispatch_ptm_sysm_request`, `run_frame_with_budget`, `update_shared_page` | `src/core/hle/service/ptm/ptm.cpp` e `src/core/hle/service/mcu/mcu_rtc.cpp` | Azahar `47578f8e8a46557774abd4d3b50d8b60d27ba694` | GPL-3.0-or-later nos arquivos consultados | Contrato PTM reexpresso em Rust | Os comandos 0x0801–0x0804 agora alteram/consultam o estado RTC real, em vez de retornar `ResultUnknown`. Consultas de bateria 0x05–0x08 usam `BatteryState`; o byte de shared page 0x85 usa o mesmo estado. Testes guest IPC cobrem SetPattern, Header, GetStatus, EmptyBatteryPattern e consultas de bateria. |
| Limite da integração | `mcu_hwc.cpp/.h` e integração de plataforma | Azahar `47578f8e8a46557774abd4d3b50d8b60d27ba694` | por arquivo | Parcial | O valor inicial de bateria é cheio e não conectado; o core expõe `set_battery_state`, mas Android/desktop ainda não leem a bateria física. A cor RGB está disponível por `System::info_led_color()`, mas ainda não é apresentada por um frontend/LED físico. O estado MCU não está incluído no formato atual de save state. O serviço MCU HWC e suas consultas de hardware continuam ausentes. |


## GSP SetPerfLogMode / GetPerfLog (23/12/2026)

| Aceris path | Fonte consultada | Revisão | Licença do arquivo | Tipo | Escopo / validação |
|---|---|---|---|---|---|
| `crates/aceris-core/src/system.rs` — `GspPerformanceRecorder`, comandos 0x11/0x12 e `dispatch_gsp_interrupt` | `src/core/hle/service/gsp/gsp_gpu.cpp/.h` (`SetPerfLogMode`, `GetPerfLog`, `PerformanceRecorder::SetEnabled/UpdateTime/GetResults`) e `src/core/hle/service/gsp/gsp_interrupt.h` (`InterruptId`) | Azahar `47578f8e8a46557774abd4d3b50d8b60d27ba694` | `gsp_gpu.cpp/.h`: GPL-3.0-or-later; `gsp_interrupt.h`: GPL-2.0-or-later | Contrato/estrutura reexpressos em Rust; nenhum trecho C++ foi copiado | 0x11 habilita e reinicia os sete pares; desabilitar congela valores; 0x12 responde com ResultSuccess + 14 u32 na ordem PSC0/PSC1/PDC0/PDC1/PPF/P3D/DMA. PDC0/PDC1 registram 16.713.680 ns por VBlank, calculados a partir de 4.481.136 ticks / 268.111.856 Hz; demais IDs ficam 0 até haver latência de conclusão modelada. Testes unitários e IPC passam pela entrega real de PDC0/PDC1. Hardware/CI pendentes.

## PTM endpoint routing — play / gets / sets (23/12/2026)

| Aceris path | Fonte consultada | Revisão | Licença do arquivo | Tipo | Escopo / validação |
|---|---|---|---|---|---|
| `crates/aceris-core/src/loader/ncsd/session/kernel.rs` — `ServiceSessionKind::Ptm`, `PtmPlay`, `PtmGets`; `crates/aceris-core/src/system.rs` — `hle_service_kind`, `dispatch_ptm_request` | Azahar `src/core/hle/service/ptm/ptm_play.cpp`, `ptm_gets.cpp`, `ptm_sets.cpp` | Azahar `47578f8e8a46557774abd4d3b50d8b60d27ba694` | PTM play/gets/sets: GPL-2.0-or-later (cabeçalhos dos arquivos consultados) | Tabelas de registro reexpressas em Rust; nenhum C++ foi copiado | PTM common commands atendem apenas os handlers não nulos (bateria, shell, step history e total steps). 0x0401 GetSystemTime só é aceito em `ptm:gets`; `ptm:play` rejeita esse comando. Comandos alarm/pedometer sem handler upstream não recebem mais um sucesso genérico. `ptm:sets` permanece endpoint aberto, mas sem implementar 0x0001, que também é nulo na referência. Testes cobrem separação de endpoint, relógio somente em gets e rejeição dos comandos nulos. |

## MCU::HWC — bateria e encaminhamento do padrão LED (23/12/2026)

| Aceris path | Fonte consultada | Revisão | Licença do arquivo | Tipo | Escopo / validação |
|---|---|---|---|---|---|
| `crates/aceris-core/src/system.rs` — `ServiceSessionKind::McuHwc`, `dispatch_mcu_hwc_request` | `src/core/hle/service/mcu/mcu_hwc.cpp` (`GetBatteryVoltage`, `GetBatteryLevel`, `SetInfoLEDPattern`) | Azahar `47578f8e8a46557774abd4d3b50d8b60d27ba694` | GPL-3.0-or-later | Contrato reexpresso em Rust; nenhum C++ foi copiado | O endpoint `mcu::HWC` é registrado. 0x0004 estima tensão pela fórmula pública 3,4–3,9 V + 0,2 V durante carregamento; 0x0005 converte os cinco níveis lógicos em 5/10/25/50/100%; 0x000A usa o mesmo parser e McuRtc do PTM. Testes unitários cobrem os três comandos e verificam que HWC altera a cor observada pelo core. Limites: percentual/tensão são aproximações a partir dos níveis coarse, não leitura física; os demais comandos MCU continuam ausentes.
