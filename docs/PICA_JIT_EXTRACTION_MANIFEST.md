# Manifesto de extração — JIT de shaders PICA200

**Data da auditoria:** 20/12/2026  
**Destino:** `aceris-core` / pipeline PICA200  
**Azahar RF:** `rfandango/azahar-rf`, commit `c6b535df8e9e157a91fa0f82ff7ab5872749cd73`

## 1. Objetivo

O Azahar RF contém um compilador que traduz programas de vertex shader PICA para código de máquina do processador host. É uma unidade diferente do Dynarmic:

- Dynarmic traduz instruções ARM guest para código host.
- O JIT PICA traduz instruções de shader do GPU guest para código host.

No Aceris, o executor de vertex shader atual está em `crates/aceris-core/src/gpu/vertex_shader.rs` e `shader_exec.rs`, conectado ao fluxo de draw. O executor é próprio do Aceris e permanece como referência/fallback. A auditoria não autoriza substituí-lo nem duplicar o estado do PICA.

## 2. Arquivos upstream confirmados

| Arquivo RF | Responsabilidade | Observação |
|---|---|---|
| `src/video_core/shader/shader_jit.cpp` | Gerenciador genérico de cache de shaders, compilação e execução. | Seleciona compilador por arquitetura host e centraliza execução. |
| `src/video_core/shader/shader_jit.h` | Contrato do gerenciador JIT e do shader compilado. | Depende das classes PICA do upstream. |
| `src/video_core/shader/shader_jit_a64_compiler.cpp` | Compilador PICA para AArch64/ARM64. | Backend prioritário para Android arm64-v8a. |
| `src/video_core/shader/shader_jit_a64_compiler.h` | Declaração da classe geradora ARM64 e entrypoint compilado. | Usa Oaknut e estruturas `ShaderSetup`. |
| `src/video_core/shader/shader_jit_x64_compiler.cpp` | Compilador PICA para x86-64. | Backend alternativo para desktop x86-64. |
| `src/video_core/shader/shader_jit_x64_compiler.h` | Declaração da classe geradora x64. | Usa Xbyak e estruturas PICA. |
| `src/video_core/pica/shader_setup.h` | Código de programa, swizzles, uniforms e dados de setup do shader. | Parte do estado GPU upstream; não é JIT por si só. |
| `src/video_core/pica/shader_unit.h` | Estado mutável por unidade de shader e entrega de atributos. | O hardware tem múltiplas shader units; o estado deve ser preservado. |
| `src/video_core/pica_types.h` | Tipos PICA partilhados. | Incluído pelo compilador e pelos caminhos de execução. |
| `src/video_core/shader/shader.cpp/.h` | Ponto de execução e seleção do motor de shader. | Requer comparação do call site com `PicaVertexShaderExecutor` do Aceris. |

### O que o compilador ARM64 executa

A tabela de despacho do compilador contém operações aritméticas e de fluxo PICA, como ADD, DP3/DP4/DPH, EX2, LG2, MUL, comparações, FLR, MAX/MIN, RCP/RSQ, MOV/MOVA, NOP/END, BREAKC, CALL/CALLC/CALLU, IF, LOOP, JMP, MAD, EMIT e SETE.

A existência da tabela não prova cobertura equivalente em todos os casos de borda. Cada opcode precisa de teste diferencial de resultado, flags/condições, swizzle, destino, precisão numérica e saída geométrica.

## 3. Dependências e revisões fixadas

| Dependência | Caminho / revisão no RF | Uso |
|---|---|---|
| Oaknut | `externals/oaknut`, commit `6b1d57ea7ed4882d32a91eeaa6557b0ecb4da152` | Emissão de instruções AArch64 e gerenciamento do bloco executável. |
| nihstro | `externals/nihstro`, commit `f4d8659decbfe5d234f04134b5002b82dc515a44` | Estruturas/opcodes de bytecode PICA (`shader_bytecode.h`). |
| Common AArch64 helpers | `src/common/aarch64/cpu_detect.h`, `oaknut_abi.h`, `oaknut_util.h` | Detecção de capacidades e convenção de chamadas/registradores do host. |
| PICA state types | `pica/shader_setup.h`, `pica/shader_unit.h`, `pica_types.h` | Estado de execução e uniforms esperados pelo compilador. |
| Boost / containers | dependências comuns do video_core | Estruturas auxiliares no setup/serialização do PICA. |

O CMake do RF compila `shader_jit_a64_compiler.cpp` somente para ARM64 e `shader_jit_x64_compiler.cpp` somente para x86-64. O target `video_core` liga Oaknut no caminho ARM64 e Xbyak no caminho x64. O núcleo comum também liga `nihstro-headers`. Para Android, a cadeia prioritária é Oaknut + nihstro + helpers AArch64 + tipos PICA.

## 4. Estado atual do Aceris

O Aceris já possui:

- execução VSH e partes de GSH no executor Rust;
- decodificação de instruções do shader PICA;
- controle de fluxo, operações vetoriais e uniforms no estado do shader;
- integração do executor ao caminho de draw/PICA;
- pipeline de geometria e consumo de atributos.

Não foi encontrado no workspace Cargo um compilador PICA host-native equivalente, nem dependências Oaknut/nihstro configuradas para esse fim. O caminho atual executa instruções com o código Rust; logo, a oportunidade é reduzir o custo de execução repetida de programas imutáveis.

O Aceris não usa o estado `ShaderSetup`/`ShaderUnit` do RF. O JIT deve ler o programa/swizzle e operar sobre um contrato de estado que corresponda às estruturas existentes `PicaVertexShaderExecutor`, sem importar outro estado PICA completo.

## 5. Contrato necessário para unificação futura

1. **Identidade de programa:** chave de cache precisa incluir todo o bytecode relevante, swizzle, estágio/entrypoint e qualquer estado que realmente altere o código gerado.
2. **Estado variável:** uniforms, registradores de execução, condições, endereços de saída e callback de geometria devem ser passados por chamada ou sincronizados explicitamente; não podem ficar congelados como constantes no cache.
3. **Memória executável:** páginas de código nativo devem ter ciclo de vida seguro, invalidação e política W^X do host.
4. **Precisão:** definir em que ponto o JIT pode usar SIMD/fused operations sem mudar resultados observáveis do shader PICA.
5. **Fallback:** opcode não suportado, estado mutável não representável ou falta de memória executável deve voltar ao executor Rust sem corromper estado.
6. **Geometria:** EMIT/SETE e saída de atributos precisam manter a ordem e os efeitos observados pelo pipeline geométrico atual.
7. **Thread safety:** compilação em background e uso do cache precisam sincronização explícita com invalidação de programas e descarte de sessão.
8. **Save state:** código host compilado não deve ser serializado; o cache deve ser recomposto a partir do programa guest.

## 6. Build e ABI

O workspace Aceris é Cargo-first e não possui CMake de raiz. O compilador Oaknut é C++ e a API de execução do shader do RF opera com classes/tipos do video_core C++. O bridge Libretro já existente não expõe o estado PICA nem o JIT interno. Portanto, o JIT não pode ser conectado por meio do bridge de diagnóstico.

Uma integração posterior precisa de uma estratégia de build C++ nativa e de uma fronteira ABI C ou wrapper equivalente. O núcleo Rust precisa continuar proprietário do estado PICA e do pipeline de draw. A simples inclusão do arquivo `shader_jit_a64_compiler.cpp` não fecha suas dependências.

## 7. Licença e proveniência

Os arquivos de JIT PICA consultados têm cabeçalhos GPL-2.0-or-later. O código depende de Oaknut e nihstro, com licenças próprias e revisões acima. Qualquer inclusão futura precisa de verificação individual dos avisos/licenças de todas as dependências e registro em `docs/AZAHAR_PROVENANCE.md`.

Este manifesto registra caminhos, responsabilidades e contratos; não reproduz o código-fonte upstream.

## 8. Plano de validação

1. Criar corpus de programas VSH reais/homebrew e sintéticos com cada opcode, fluxo de controle e swizzle.
2. Executar cada programa no executor Aceris e no backend compilado, comparando todos os registradores/saídas e flags observáveis.
3. Variar uniforms e condições com o mesmo programa para detectar constantes congeladas indevidamente.
4. Testar CALL/IF/LOOP/ BREAKC, EMIT/SETE, limites de programa, instruções inválidas e encerramento de shader.
5. Validar NaN/Inf, saturação, precisão de f24, arredondamento e tratamento de valores subnormais.
6. Invalidar/recompilar após alteração do código guest e testar reutilização de cache entre draws.
7. Medir tempo de compilação, cache hit rate e tempo de execução em Android ARM64 e desktop x64.
8. Comparar frame time e instruções CPU do pipeline completo, não apenas um benchmark isolado de shader.

## 9. Estado da extração

| Unidade | Estado |
|---|---|
| Gerenciador JIT genérico | Arquivos e função identificados |
| Compilador ARM64 | Arquivos, tabela de opcodes e dependências identificados |
| Compilador x64 | Arquivos e dependência principal identificados |
| Estado PICA upstream exigido | Identificado |
| Equivalente executor Aceris | Identificado; não deve ser substituído |
| Build C++ dentro do Aceris | Ainda inexistente |
| ABI e contratos de estado | Precisam de unificação posterior |
| Código executável importado/conectado | Não nesta fase |

**Decisão:** JIT PICA ARM64 é candidato de alta prioridade para Android, depois de fechar a cadeia Dynarmic e o build C++ comum. É um componente separado do JIT ARM guest; os dois não podem compartilhar cache, estado ou testes como se fossem o mesmo motor.
