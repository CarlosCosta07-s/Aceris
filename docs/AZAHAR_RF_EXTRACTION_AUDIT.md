# Auditoria de extração de componentes — Azahar RF

**Data da revisão:** 20/12/2026  
**Branch do Aceris:** `main`  
**Revisão de referência:** `rfandango/azahar-rf` em `c6b535df8e9e157a91fa0f82ff7ab5872749cd73`  
**Escopo desta revisão:** primeira triagem dos componentes que podem preencher lacunas do núcleo Aceris. Não representa auditoria integral de todos os arquivos do upstream.

## Decisão de arquitetura

O resultado deve ser um único núcleo Aceris-Core. O código já existente no Aceris permanece preservado e continua sendo o proprietário do estado da sessão guest. Azahar RF é uma fonte de componentes complementares, não o runtime principal e não uma segunda implementação executada em paralelo.

O trabalho segue duas fases obrigatórias:

1. **Extração e inventário:** identificar componentes completos e realmente ausentes, registrar seus arquivos, revisão, licença, dependências e limites. As unidades aprovadas ficam isoladas e sem adaptação de lógica ou conexão com o runtime Aceris.
2. **Unificação:** somente depois de terminar o inventário e a extração aplicável, criar adaptadores e ligar os componentes aos contratos existentes do Aceris, sem apagar ou reescrever o código original.

A comparação deve ser feita no commit fixado acima, e não em uma branch móvel. Cada arquivo importado exige revisão individual do cabeçalho e da licença. Preserve avisos de copyright, textos de licença e proveniência.

## Base Aceris já existente

A primeira triagem confirmou que o núcleo não está vazio nem precisa ser substituído. Entre as unidades já presentes:

| Área | Código Aceris observado | Consequência para a extração |
|---|---|---|
| Sistema e serviços | `crates/aceris-core/src/system.rs` | O estado de console, serviços e ciclo de execução já estão concentrados no `System`; novos handlers devem complementar essa implementação. |
| PICA200 e registradores | `crates/aceris-core/src/gpu/pica200.rs` | Já existe modelo de registradores, interpretação de command lists e captura de estado de draw. Não importar outro estado PICA completo. |
| Rasterização de fragmentos | `crates/aceris-core/src/gpu/fragment_rasterizer.rs` e `fragment_pipeline.rs` | Já existe rasterizador CPU com pipeline de fragmentos, TEV, texturas e testes. A comparação precisa ser por função ausente. |
| Áudio HLE | `crates/aceris-core/src/dsp.rs` | Já existe implementação HLE extensa com vozes, filtros, interpolação e mixer. A importação integral do subsistema seria duplicação. |
| Infraestrutura de `ir:rst` | `crates/aceris-core/src/ir_rst.rs` | Parte do comportamento já está registrado em `docs/AZAHAR_PROVENANCE.md`. Não reimportar o mesmo comportamento. |

O ledger `docs/AZAHAR_PROVENANCE.md` registra outras funções e algoritmos já derivados de Azahar. Ele deve ser consultado antes de qualquer nova extração.

## Componentes Azahar RF identificados

| Prioridade | Fonte upstream no commit fixado | Estado no Aceris | Decisão desta fase |
|---|---|---|---|
| Alta | `src/core/hle/service/gsp/gsp_gpu.h` e `gsp_gpu.cpp` | O Aceris já trata fila GSP, interrupções e comandos em `system.rs`, mas ainda há lacunas de serviço e integração. | Comparar os handlers individualmente: registradores, transferências, cópias, preenchimento, interrupções, memória compartilhada e permissões. A unidade C++ completa depende do kernel, processos, memória, PICA e ciclo de quadros; não é um módulo autônomo. |
| Alta | `src/core/hle/service/ndm/ndm_u.cpp` | `ndm:u` está classificado como parcial na matriz de capacidades. | Comparar tabela de comandos, parâmetros, estados e códigos de retorno. Selecionar somente comandos ausentes. |
| Média | `src/core/hle/service/ptm/ptm_sysm.cpp` | `ptm:sysm` está classificado como parcial na matriz de capacidades. | Comparar cada comando e sua semântica antes de selecionar componentes. |
| Média | `src/video_core/pica/pica_core.h` e `pica_core.cpp` | O Aceris já tem PICA200, command lists, estados de geometria e IRQ. A ISA de shaders ainda é parcial. | Mapear instruções e efeitos de registradores ausentes. O arquivo depende de memória do sistema, shader engine, NIHSTRO, registradores e interfaces de rasterização; não importar o PICA inteiro. |
| Média | `src/video_core/renderer_software/sw_rasterizer.h`, `sw_rasterizer.cpp`, `sw_clipper.cpp`, `sw_lighting.cpp` e `sw_texturing.cpp` | Existe rasterizador próprio no Aceris, mas ainda há lacunas de precisão, multisample e recursos específicos. | Comparar algoritmos pequenos de clipping, interpolação, iluminação, texturização e testes de fragmento. Não criar um segundo rasterizador ativo. |
| Baixa, após diff | `src/audio_core/hle/source.h/.cpp`, `mixers.h/.cpp`, `effects.cpp` e `interpolate.cpp` | O `dsp.rs` do Aceris já cobre muitos comportamentos e o ledger registra vários ports anteriores. | Fazer diff função por função. Só considerar efeitos, condições de borda ou semânticas que estejam realmente ausentes; não importar o engine de áudio completo. |
| Não elegível nesta revisão | `src/core/hle/service/gsp/gsp_lcd.h/.cpp` | A matriz Aceris marca `gsp::Lcd` como não implementado. Entretanto, no commit RF auditado, o `gsp_lcd.cpp` tem apenas 963 bytes e não expõe handlers funcionais identificáveis. | Não classificar como componente pronto. Procurar outra fonte/revisão ou implementar o comportamento de forma independente depois de especificar os comandos. |
| Não confirmado | Caminho GAS do PICA200 | A matriz Aceris marca GAS volumétrico como ausente. | A triagem dos arquivos de rasterização consultados não confirmou uma implementação GAS pronta. Não declarar que o Azahar RF resolve essa lacuna sem localizar e validar a implementação completa. |

## Comparação funcional inicial — GSP e HLE

A leitura dos símbolos do serviço upstream e do `system.rs` atual permite um recorte mais preciso:

### GSP_GPU

O Aceris já possui, com nomes próprios, os seguintes caminhos guest: fila GSP, registro e remoção de clientes, direitos de renderização, entrega de interrupções, leitura e resolução de framebuffer, submissão de command lists PICA, DMA, display transfer, texture copy, memory fill e operações de cache. Também há testes para coerência CPU/GPU, interrupções, filas, memória física e apresentação dos LCDs.

No serviço upstream, os símbolos correspondentes incluem `SetCommandList`, `SetBufferSwap`, `RequestDma`, `SetDisplayTransfer`, `SetTextureCopy`, `SetMemoryFill`, operações de cache, registro de relay queue e direitos de GPU. Portanto, importar o serviço inteiro duplicaria grande parte do comportamento que já existe no Aceris.

Os seguintes grupos upstream merecem comparação específica com os comandos e efeitos atuais do Aceris, mas **ainda não estão confirmados como ausentes** apenas pela diferença de nomes:

- captura/consulta de atualização de framebuffer e obtenção de command buffer;
- gravação/armazenamento de cache e reset do núcleo GPU;
- captura de informações de display;
- persistência da área de sistema da VRAM;
- configurações por programa e prioridades internas;
- logs de desempenho e comandos de diagnóstico;
- controle de LED, comando de teste e configuração AXI/QoS.

Alguns itens podem ser opcionais, diagnósticos ou equivalentes a funções Aceris com outro nome. Eles só entram no inventário de extração depois de uma comparação de parâmetros, resultados, efeitos colaterais e uso por software guest.

### NDM e PTM

O dispatcher `dispatch_ndm_request` do Aceris já cobre uma faixa ampla de comandos `ndm:u`, incluindo exclusividade, bloqueio, suspensão/retomada, consulta de status, intervalos e máscaras de daemons. Isso é coerente com a classificação parcial da matriz: a limitação principal descrita é não executar networking nem daemons online. Copiar o serviço `NDM_U` completo não resolveria essa lacuna automaticamente.

O caminho `ptm:sysm` do Aceris fornece respostas determinísticas para consultas básicas de bateria, tampa, passos e modelo. O arquivo upstream `ptm_sysm.cpp` é pequeno; ainda é necessário comparar cada comando antes de concluir que há implementação adicional pronta para extrair.

### Resultado de prioridade

1. **GSP_GPU:** continuar a comparação semântica dos grupos listados acima. A maior parte do caminho de renderização comum já tem equivalente Aceris; procurar só comandos/efeitos faltantes.
2. **PICA200:** focar nas instruções VSH/GSH, efeitos de registradores e casos de rasterização ausentes, não no subsistema inteiro.
3. **Áudio:** manter em espera até o diff funcional do `dsp.rs` com source/mixer/effects, porque há sobreposição substancial.
4. **NDM/PTM:** sem importação ampla; completar apenas o comportamento funcional que realmente não esteja no dispatcher Aceris.
5. **GSP_LCD e GAS:** continuam fora da lista de componentes prontos confirmados nesta revisão.

## Auditoria por função — GSP_GPU e PTM

Esta seção registra a comparação direta entre os handlers da revisão Azahar RF fixada e os caminhos equivalentes do Aceris em `main`. O status é funcional: nomes de comando iguais não provam equivalência, e um handler que só responde sucesso não conta como recurso implementado.

### GSP_GPU — diferenças confirmadas

| Comando / função | Azahar RF na revisão fixada | Aceris em `main` | Decisão para a fase de extração |
|---|---|---|---|
| `WriteHWRegs`, `WriteHWRegsWithMask`, `WriteHWRegRepeat`, `ReadHWRegs` (0x01–0x04) | Implementados com validação de faixa, leitura/escrita de registradores e efeitos no GPU. | O Aceris possui caminho próprio para os quatro comandos, incluindo validação de registradores e acesso à sessão ARM11. | Equivalentes existentes. Não trazer um segundo modelo de registradores. |
| `SetBufferSwap` (0x05) | Publica a configuração de framebuffer no GPU. | Há tratamento IPC e atualização do framebuffer/LCD no núcleo atual. | Não importar o handler completo. |
| `SetCommandList` e `RequestDma` (0x06–0x07) | Os handlers IPC do upstream são stubs que apenas retornam sucesso. | O Aceris executa command lists e DMA pelo caminho GX da memória compartilhada. | Não são fontes de implementação pronta; preservar o caminho Aceris. |
| `FlushDataCache` e `InvalidateDataCache` (0x08–0x09) | O helper do upstream não emula cache de CPU. | O Aceris já encaminha manutenção de cache para a memória/CPU guest. | Não importar um no-op sobre o caminho já implementado. |
| `RegisterInterruptEvents` (0x0A) | O handler chama `Unsupported`. | O Aceris usa relay queue, event handles e despacho de IRQ próprios. | Não elegível como componente pronto. |
| `SetLcdForceBlack` (0x0B) | Verifica o direito de GPU e ativa `Pica::ColorFill`; depois de reset forçado, desativar exige o direito de GPU. | Integrado em `main`: o parâmetro booleano atualiza um estado no `System`, aplicado às três superfícies após scanout Rust e cópia de frame Azahar. A ativação produz preto opaco; a desativação libera o próximo frame produzido. | Complemento integrado e documentado em `docs/AZAHAR_PROVENANCE.md`. Limite: aplica na saída LCD, não no pipeline PICA; `ResetGpuCore` e o gate de direito após reset forçado continuam pendentes. CI/hardware pendentes. |
| `TriggerCmdReqQueue` (0x0C) | Processa a fila GX do cliente com direito de GPU. | O Aceris já despacha a fila GX, verifica direitos e executa os comandos suportados. | Equivalente existente. |
| `SetDisplayTransfer`, `SetTextureCopy`, `SetMemoryFill` (0x0D–0x0F, interface IPC GSP) | Os três handlers IPC do upstream chamam `Unsupported`. | O Aceris implementa essas operações no formato de comandos da fila GX: transferência, cópia de textura e preenchimento de memória. | Não copiar os handlers IPC upstream; eles não contêm a implementação procurada. |
| `SetAxiConfigQoSMode` (0x10) | Apenas aceita o parâmetro e registra que o recurso está stubbed. | O Aceris também aceita sem modelar registradores AXI/QoS. | Sem componente pronto para importar. |
| `SetPerfLogMode` / `GetPerfLog` (0x11–0x12) | `SetEnabled` zera ao habilitar; `GetResults` retorna pares delta/sum para PSC0, PSC1, PDC0, PDC1, PPF, P3D e DMA. | Integrado em `main`: 0x11 habilita/desabilita e 0x12 retorna ResultSuccess + 14 valores. PDC0/PDC1 usam o período ARM11 de 16.713.680 ns; tempos dos demais IRQs seguem zero porque o kernel ainda não modela sua latência. | Interface IPC concluída e testada; instrumentação temporal parcial, não apresentar os zeros dos demais IRQs como medição real. |
| `RegisterInterruptRelayQueue`, `UnregisterInterruptRelayQueue` e direitos (0x13–0x17) | Implementados com estado por sessão e gerenciamento de clientes. | O Aceris já tem registro de cliente, relay queue, aquisição, espera, transferência e liberação de direitos. | Não importar uma segunda implementação de sessão/concorrência. |
| `ImportDisplayCaptureInfo` (0x18) | Consulta o cache de `GetFrameBufferInfo` para o cliente com direito de GPU, retorna os descritores top/bottom e agenda `force_buffer_swap` quando há publicação dirty. | Integrado em `main`: lê o anel de shared memory do proprietário, seleciona `index & 1`, devolve endereços guest/formato/stride, limpa apenas `NEW_DATA`, preserva cache sem publicação nova e aplica a troca pendente no próximo VBlank. O caminho `DisplayTransfer` também sincroniza o mesmo cache. | Complemento funcional integrado e registrado em `docs/AZAHAR_PROVENANCE.md`. Testes cobrem os dois painéis, slots alternados, cache, flags e VBlank. CI/hardware pendentes. |
| `SaveVramSysArea` / `RestoreVramSysArea` (0x19–0x1A) | Exigem `AllowSaveVramSysArea` (relay flag bit 0); backup em dois estágios de bancos VRAM, cópia dos framebuffers para as três áreas reservadas e restore em ordem reversa. | Integrado no Aceris com snapshots esparsos por bancos de 0x80000 bytes, verificação da flag, cópia/clear Top/Bottom, restauração dos metadados e testes que conferem bytes e máscaras de banco. | Implementação de memória, permissões e semântica assíncrona concluída: a thread ARM11 fica Waiting e só recebe resposta após ambos os swaps no próximo VBlank. Teste guest/IPC verifica suspensão e wake para Save e Restore. CI e validação em hardware pendentes. |
| `ResetGpuCore` (0x1B) | Exige direito de GPU; `DoResetGpuCore` ativa color-fill preto e força a reaplicação dos dois framebuffers. O upstream deixa os detalhes de reset PICA de baixo nível como TODO. | Integrado: verifica o direito do cliente, ativa o black state compartilhado do LCD e marca ambos os painéis para swap no próximo VBlank. | Implementação parcial alinhada ao comportamento observável de referência; não limpa registradores PICA nem memória VRAM e não deve ser anunciada como reset completo do hardware. CI/hardware pendentes. |
| `SetLedForceOff` (0x1C) | Stub que retorna sucesso. | Aceitação sem estado de LED. | Não elegível como código funcional pronto. |
| `SetTestCommand` (0x1D) | Chama `Unsupported`. | Sem handler equivalente. | Não elegível. |
| `SetInternalPriorities` (0x1E) | Valida prioridades, mas o efeito de prioridade permanece stubbed. | O Aceris aceita o comando sem aplicar prioridades. | Diferença pequena de validação; registrar para compatibilidade, não tratar como subsistema pronto. |
| `StoreDataCache` (0x1F) | No-op documentado no upstream. | Aceito como no-op. | Nenhum ganho de extração. |

**Prioridade GSP resultante:** preservar o caminho GX e os estados implementados; backup/restauração VRAM, `ResetGpuCore` observável, IPC até VBlank e o contrato de `SetPerfLogMode`/`GetPerfLog` já estão cobertos. O GSP permanece parcial por causa do reset PICA de baixo nível (TODO na referência), das latências de PPF/P3D/DMA/PSC ainda não modeladas, do restante do caminho GX e da ausência de validação em hardware. `SetLcdForceBlack` e `ImportDisplayCaptureInfo` mantêm os limites descritos no ledger. Os auxiliares que dependem de memória guest, GPU, LCD, sessões e permissões não são módulos autônomos só porque estão em um único arquivo C++.

### PTM — funções prontas e ausentes

| Função / comando | Azahar RF na revisão fixada | Aceris em `main` | Decisão |
|---|---|---|---|
| `GetAdapterState`, `GetShellState`, `GetBatteryLevel`, `GetBatteryChargeState` (0x05–0x08) | Implementados como consultas do estado do módulo PTM. | O perfil determinístico Aceris já responde a essas consultas básicas. | Sem importação necessária. |
| `GetPedometerState` (0x09) | O nome aparece na tabela, mas o handler está nulo. | Não implementado. | O upstream não fornece função pronta para importar. |
| `GetStepHistoryEntry` (0x0A) | Handler nulo. | Não implementado. | Não elegível. |
| `GetStepHistory` (0x0B) | Implementado: preenche o buffer mapeado com a contagem configurada por hora e devolve o descritor do buffer. | O dispatcher Aceris não atende o comando 0x0B. | Candidato confirmado. Dependências: leitura dos parâmetros IPC, buffer mapeado e política de passos configurável/determinística. |
| `GetTotalStepCount` (0x0C) | Implementado, devolvendo a contagem total (zero na configuração padrão upstream). | Aceris já responde zero. | Equivalente suficiente para o perfil atual. |
| `SetPedometerRecordingMode`, `GetPedometerRecordingMode`, `GetStepHistoryAll` (0x0D–0x0F) | Handlers nulos na tabela consultada. | Não implementados. | Não elegíveis como código pronto. |
| `CheckNew3DS` (0x040A) | Implementado com base no perfil/configuração de modelo do console. | Aceris responde atualmente com perfil Old-3DS fixo. | Diferença de configuração; útil quando o Aceris expuser perfil O3DS/N3DS, mas não exige importar o módulo PTM inteiro. |
| `SetInfoLEDPattern`, `SetInfoLEDPatternHeader`, `GetInfoLEDStatus`, `SetBatteryEmptyLEDPattern` (0x0801–0x0804) | Os handlers PTM chamam o MCU RTC; o RTC mantém padrão RGB de 32 posições e atualiza a cor a 512 Hz (agendado por callbacks de 60 Hz). | Aceris tem `services/mcu.rs` e conecta os quatro comandos a um estado RTC determinístico: layout 0x64, header, interpolação RGB, repetição/status e padrão de bateria crítica. O tempo avança com o tempo virtual do guest. | Estado lógico/IPC e testes integrados; ainda falta input da bateria física, saída RGB em frontend, MCU HWC e persistência nos save states. |
| `GetSoftwareClosedFlag` (0x080F) | Implementado; retorna o sinalizador de encerramento. | Aceris responde falso/zero. | Mesmo comportamento padrão; sem importação necessária. |

O ponto de entrada de `ptm:sysm` está em `ptm_sysm.cpp`, mas várias operações compartilhadas são implementadas em `ptm.cpp`. Portanto, qualquer unidade candidata deve registrar os dois arquivos e suas dependências, e não copiar apenas a tabela de registro de comandos. A família PTM não deve ser importada integralmente: há handlers nulos e vários comportamentos que o Aceris já fornece.

### NDM — comparação e decisão

O dispatcher `ndm:u` do Aceris já cobre o mesmo conjunto principal de operações stateful que aparece implementado em `ndm_u.cpp`: exclusividade, lock/unlock, suspensão e retomada de daemons, consulta de status, contadores, intervalos e máscaras padrão. No Azahar RF, esses handlers também são marcados como stubbed e não iniciam serviços de rede. Os comandos de estado corrente/alvo e outros slots nulos na tabela upstream não são candidatos de extração. **Decisão:** não importar `NDM_U` completo nem duplicar o dispatcher Aceris; manter apenas comparação pontual de códigos de retorno e regras de estado.

### Licença por arquivo e proveniência

Não inferir a licença de todos os componentes a partir de um único arquivo ou apenas da licença raiz. Os cabeçalhos da revisão fixada mostram, entre outros:

| Arquivo upstream | Cabeçalho do próprio arquivo |
|---|---|
| `src/core/hle/service/gsp/gsp_gpu.h` | GPL-3.0-or-later |
| `src/core/hle/service/gsp/gsp_gpu.cpp` | GPL-3.0-or-later |
| `src/core/hle/service/ndm/ndm_u.h` | GPL-2.0-or-later |
| `src/core/hle/service/ndm/ndm_u.cpp` | GPL-2.0-or-later |
| `src/core/hle/service/ptm/ptm_sysm.h` | GPL-2.0-or-later |
| `src/core/hle/service/ptm/ptm_sysm.cpp` | GPL-3.0-or-later |
| `src/core/hle/service/ptm/ptm.cpp` | GPL-3.0-or-later |

Cada componente futuro exige proveniência por arquivo, preservação do aviso de copyright e confirmação da licença aplicável antes de qualquer distribuição. A auditoria acima registra funcionalidades e dependências; não é uma autorização para omitir os cabeçalhos ou consolidar licenças diferentes sem revisão.

## Auditoria por função — PICA200, shaders e rasterização

A comparação desta etapa foi feita contra os módulos ativos do Aceris (`shader_exec.rs`, `draw_exec.rs`, `fragment_rasterizer.rs`, `pica200.rs`) e os arquivos da revisão RF fixada. O objetivo é encontrar unidades completas, não trocar o executor ou rasterizador existente.

### ISA de vertex/geometry shader

| Fonte Azahar RF | Conteúdo confirmado | Situação Aceris | Decisão |
|---|---|---|---|
| `src/video_core/shader/shader_interpreter.cpp` e `shader_interpreter.h` | Interpretador C++ com operações aritméticas, comparações, fluxo de controle, chamadas e instruções de geometria. | `gpu/shader_exec.rs` já decodifica e executa um conjunto muito próximo, incluindo operações aritméticas, CMP, CALL, IF, LOOP, BREAK e EMIT/SETEMIT; a execução GSH também está conectada a `draw_exec.rs`. | Não importar o interpretador inteiro: ele depende de `ShaderSetup`, `ShaderUnit`, tipos PICA, estado de uniforms e estruturas de saída próprios do upstream. Fazer comparação semântica e testes diferenciais por instrução antes de qualquer complemento. |
| `src/video_core/pica/geometry_pipeline.cpp` e `geometry_pipeline.h` | Três backends de entrada GSH: point, fixed primitive e variable primitive; contém também serialização de estado/run-ahead. | `draw_exec.rs` já possui caminhos correspondentes aos três modos e executa o shader geométrico. | Não importar um segundo geometry pipeline. Comparar regras de formação de lote, stride, índice, flush e bordas de estado. A parte run-ahead não é requisito do executor guest atual e precisa de avaliação própria. |
| `src/video_core/shader/shader.cpp` | Seleciona o engine de shader e mantém o ponto comum de execução. | O Aceris chama seu executor Rust diretamente a partir do fluxo de draw. | Não transplantar o dispatcher de engine antes de definir o contrato de ABI; ele não é uma função isolada. |

### Otimização JIT para Android/ARM64

O Azahar RF possui um caminho JIT de CPU real para shaders PICA, ausente no Aceris:

| Fonte upstream | Função | Dependências / acoplamento | Estado para o inventário |
|---|---|---|---|
| `src/video_core/shader/shader_jit.h/.cpp` | Cache de shaders compilados; compilação síncrona ou em worker de fundo; encaminhamento da execução para o shader nativo. | `ShaderSetup`, `ShaderUnit`, hash do programa/swizzle e worker de compilação upstream. | Candidato confirmado de otimização; não é drop-in para o executor Rust. |
| `src/video_core/shader/shader_jit_a64_compiler.h/.cpp` | Emissão de código de máquina ARM64 para instruções PICA. | `common/aarch64/oaknut_abi.h`, `oaknut_util.h`, detecção de CPU, `nihstro/shader_bytecode.h`, tipos e registradores PICA. | Maior prioridade de comparação de performance para Android ARM64, mas exige inventário de toda a cadeia de emissão e de sua licença por arquivo. |
| `src/video_core/shader/shader_jit_x64_compiler.h/.cpp` | Backend JIT x86-64. | Xbyak, intrinsics SSE e utilitários x64 do upstream. | Candidato específico de desktop; não necessário para o primeiro alvo Android. |

**Ordem sugerida dentro do PICA:** manter o interpretador Rust como referência de correção; medir custo de shader por draw; estudar o caminho ARM64 JIT como unidade separada e só então decidir um adaptador de execução. Não trocar o runtime guest ou o formato de estado do Aceris para acomodar o JIT.


Manifesto detalhado do JIT de shaders PICA, com arquivos, revisões Oaknut/nihstro, fronteiras de estado e testes diferenciais: [docs/PICA_JIT_EXTRACTION_MANIFEST.md](PICA_JIT_EXTRACTION_MANIFEST.md).

### Rasterizador software, GAS e multisample

| Fonte Azahar RF | Comportamento confirmado | Situação Aceris | Decisão |
|---|---|---|---|
| `src/video_core/renderer_software/sw_rasterizer.h/.cpp` | Clipping de triângulos, viewport, cobertura, interpolação, texturas, iluminação, TEV, fog, alpha, depth e stencil. | `fragment_rasterizer.rs`, `geometry.rs`, `fragment_pipeline.rs` e módulos associados já executam esses estágios com estruturas Aceris e testes próprios. | Não importar o rasterizador inteiro nem criar um segundo caminho ativo. Fazer diff por regra numérica e caso de borda. |
| `src/video_core/renderer_software/sw_lighting.h/.cpp` | Iluminação de fragmento, LUTs, bump e shadow. | O Aceris já possui iluminação e integração de bump/shadow no pipeline. | Equivalência parcial a verificar por vetores de entrada/saída e ordenação das operações; não há lacuna de subsistema demonstrada. |
| `src/video_core/renderer_software/sw_texturing.h/.cpp` | Coordenadas, wrapping, operações TEV e combinações de cor/alfa. | O Aceris já possui wrapping, decodificação, seleção de textura e TEV. | Sem importação ampla; comparar arredondamento, filtros e coordenadas de borda. |
| `src/video_core/renderer_software/sw_clipper.h/.cpp` | Rotinas auxiliares de clipping e coordenadas de textura/cubo. | O Aceris tem clipping próprio, com política explícita de planos e quantização subpixel. | Comparação de precisão apenas; nenhuma unidade autônoma pronta foi confirmada. |

A revisão do caminho de rasterização software não revelou uma implementação volumétrica GAS completa para importar. O Aceris já armazena registradores e LUT GAS, mas o efeito de fragmento permanece como fallback transparente; portanto, GAS não pode ser marcado como componente pronto do Azahar RF. Também não foi identificada uma implementação multisample concluída nesse caminho. Esses dois itens continuam lacunas do Aceris que esta fonte, nesta revisão, não resolve.

### Licenças dos arquivos PICA auditados

Os cabeçalhos dos arquivos consultados indicam GPLv2-or-later para os seguintes grupos:

- `src/video_core/shader/shader_interpreter.cpp/.h`
- `src/video_core/shader/shader.cpp`
- `src/video_core/shader/shader_jit.cpp`
- `src/video_core/shader/shader_jit_a64_compiler.cpp/.h`
- `src/video_core/shader/shader_jit_x64_compiler.cpp/.h`
- `src/video_core/pica/geometry_pipeline.cpp/.h`
- `src/video_core/renderer_software/sw_rasterizer.cpp/.h`
- `src/video_core/renderer_software/sw_lighting.cpp/.h`
- `src/video_core/renderer_software/sw_texturing.cpp/.h`
- `src/video_core/renderer_software/sw_clipper.cpp`
- `src/video_core/pica_types.h`

As dependências auxiliares precisam de revisão separada; o cabeçalho de um arquivo não determina a licença de todos os seus includes. Para o JIT ARM64, conferir individualmente os arquivos Oaknut e os componentes de `nihstro` antes de considerar qualquer distribuição.

### Resultado atualizado da extração

1. **GSP:** metadados de captura, backup/restauração VRAM, color-fill LCD e performance logging são os candidatos concretos já registrados.
2. **PTM:** histórico de passos e estado MCU/LED são candidatos concretos, condicionados às interfaces de buffer e RTC.
3. **PICA Android:** JIT ARM64 é o candidato mais claro de otimização completa no upstream; necessita inventário fechado das dependências e adaptação futura de ABI.
4. **PICA funcional:** interpretador, geometry pipeline e rasterizador software já têm contrapartes substanciais no Aceris; comparação diferencial é mais adequada que importação integral.
5. **GAS e multisample:** não há implementação pronta confirmada no caminho software revisado do Azahar RF.

Nenhuma dessas decisões autoriza duplicar registradores, estados de draw, memória guest, LCD ou filas. A fase atual permanece inventário e triagem; a integração só começa depois de fechar o conjunto de unidades candidatas e suas dependências.

## Dependências e riscos

### Serviço GSP_GPU

O código upstream consultado inclui dependências do framework HLE, processos, memória compartilhada, memória guest, core timing, GPU, PICA, registradores LCD, eventos e gerenciamento de interrupções. Isso torna a implementação um candidato de alto valor para comparação, mas não um arquivo que possa ser simplesmente compilado isoladamente dentro do Aceris.

### PICA e rasterização

Os módulos upstream dependem de tipos matemáticos, memória do sistema, shader engine e interfaces internas do renderer. O Aceris já tem modelos próprios desses estados. A extração deve registrar cada função candidata e seus contratos, para evitar duas cópias de registradores, caches, surfaces ou estados de draw.

### Áudio

Os arquivos upstream de vozes, mixers, efeitos e interpolação se sobrepõem diretamente ao `dsp.rs` existente. Como já há funções derivadas documentadas, a diferença precisa ser medida com testes e não estimada pelo nome do arquivo.

### Android e renderer Vulkan

O README do Azahar RF declara suporte direcionado a GPUs Adreno. Otimizações ligadas ao Turnip ou a características específicas desses drivers não são componentes portáveis automaticamente para todos os dispositivos Android nem para Windows/Linux/macOS. Elas não devem ser importadas como requisito do núcleo comum.

## Ordem de trabalho após esta triagem

1. Fechar o inventário GSP_GPU e os handlers HLE NDM/PTM ausentes.
2. Fazer o mapa de lacunas da ISA PICA200 e de seus efeitos de registradores.
3. Comparar clipping, fragmentos, texturas e iluminação do rasterizador software, isolando somente diferenças verificadas.
4. Completar a comparação do áudio HLE sem duplicar o que já está no Aceris.
5. Só então encerrar a fase de extração e iniciar a fase de adaptadores/unificação.

## Limites desta auditoria

Esta é uma triagem inicial dos caminhos citados, não uma prova de que todos os diretórios de Azahar RF foram examinados. Nenhuma funcionalidade foi marcada como integrada apenas por existir no upstream. Cada candidato ainda precisa de comparação semântica, revisão de licença por arquivo e testes específicos.

**Nenhum código guest do Aceris foi substituído nesta etapa.** O objetivo aqui é evitar importação duplicada ou falsa compatibilidade antes de começar a unificação.


## Inventário ampliado — endpoints HLE sem implementação no Aceris

**Snapshot conferido:** `d5e4d769694929c64b9e290a318701eb1b00549b` na branch `main`; Azahar RF `c6b535df8e9e157a91fa0f82ff7ab5872749cd73`.

A inspeção da tabela `STUB_SERVICES` em `crates/aceris-core/src/system.rs` encontrou 40 endpoints registrados. Desses, 15 usam `StubKind::Unsupported`. Isso é um inventário de endpoints, não uma contagem de 15 subsistemas completamente ausentes: há aliases de serviço e vários comandos parcialmente tratados em dispatchers compartilhados.

### Candidatos com implementação upstream real

| Grupo | Endpoints Aceris | Arquivos Azahar RF a inventariar | Dependências que impedem tratar o grupo como drop-in | Prioridade de extração |
|---|---|---|---|---|
| PTM e MCU | `ptm:play`, `ptm:gets`, `ptm:sets` (os caminhos `ptm:sysm` e `ptm:u` já têm atendimento parcial no Aceris) | `src/core/hle/service/ptm/ptm.cpp/.h`, `ptm_play.cpp/.h`, `ptm_gets.cpp/.h`, `ptm_sets.cpp/.h`, `ptm_u.cpp/.h`, `ptm_sysm.cpp/.h`; `src/core/hle/service/mcu/mcu_hwc.cpp/.h`, `mcu_rtc.cpp/.h` e módulos-base MCU | Estado comum do PTM, relógio/RTC, bateria, padrões de LED, eventos e compartilhamento de memória. Os três arquivos de interface PTM são pequenos, mas delegam o comportamento comum a `ptm.cpp`; importar só os dispatchers não fornece a função completa. | **Alta para fechar a família local PTM**, após análise de licença por arquivo e dependências MCU. |
| Infravermelho | `ir:u` (Aceris também mantém `ir:USER` em perfil sem periférico) | `src/core/hle/service/ir/ir_u.cpp/.h`, `ir_user.cpp/.h`, `ir_rst.cpp/.h` e, se necessário, `extra_hid.cpp/.h` | Buffer compartilhado, filas de pacotes, eventos, estado de conexão e backend de entrada/periférico. `ir_u.cpp` isolado é apenas a entrada de serviço; a lógica está em outros arquivos. | **Média**; separar primeiro as funções sem dependência física. |
| Wireless UDS e Download Play | `nwm::UDS`, `dlp:SRVR`, `dlp:CLNT`, `dlp:FKCL` | `src/core/hle/service/nwm/nwm_uds.cpp/.h`, `uds_beacon.cpp/.h`, `uds_connection.cpp/.h`, `uds_data.cpp/.h`; diretório `src/core/hle/service/dlp/` completo | Camada `network/`, pacotes Wi-Fi, salas/membros, CFG, FS, memória compartilhada, eventos e temporização. Não é uma unidade autônoma e não deve ser ligada ao runtime antes do inventário de rede. | **Média/baixa para o primeiro teste de jogo**; alta somente quando multiplayer local for prioridade. |
| HTTP | `http:C` | `src/core/hle/service/http/http_c.cpp/.h` e certificados correspondentes em `src/core/hle/service/http/` | Sockets, TLS/SSL, certificados, armazenamento de sessão e bibliotecas externas. O Aceris ainda opera sem uma pilha de rede guest completa. | **Baixa para boot e renderização**; manter como grupo separado de rede. |

### Endpoints que não devem ser tratados como módulos prontos apenas por existirem

| Endpoint | Fonte consultada | Resultado da triagem |
|---|---|---|
| `gsp::Lcd` | `src/core/hle/service/gsp/gsp_lcd.cpp/.h` | O arquivo de implementação tem apenas 963 bytes; não foi confirmada lógica funcional de serviço LCD que preencha a lacuna Aceris. |
| `qtm:u` | Diretório `src/core/hle/service/qtm/` | Os arquivos de endpoint são apenas dispatchers muito pequenos; ainda não há implementação de tracking pronta identificada para importar. |
| `mvd:STD` | `src/core/hle/service/mvd/mvd_std.cpp/.h` | O dispatcher é pequeno e não comprova a existência do decoder completo no serviço. Não classificar como decoder de vídeo pronto. |
| `pxi:dev` | `src/core/hle/service/pxi/dev.cpp/.h` | A implementação de endpoint é pequena; não foi validada como um conjunto funcional independente. |
| `nim:aoc` | `src/core/hle/service/nim/nim_aoc.cpp/.h` | Não classificar como módulo de conteúdo adicional completo sem confirmar dependências e handlers. |
| `ssl:C` | `src/core/hle/service/ssl/ssl_c.cpp/.h` | Não importar separadamente de HTTP/TLS; confirmar primeiro o alcance real dos handlers e a pilha criptográfica. |

### Ordem de trabalho da extração

1. Fechar o pacote de dependências PTM/MCU por arquivo e por licença; a interface PTM isolada não contém toda a implementação.
2. Mapear a parte de IR que pode funcionar sem periférico físico, distinguindo `ir:u`, `ir:USER` e `ir:rst`.
3. Manter NWM/UDS e DLP em uma trilha de rede separada; não acrescentar uma segunda pilha de rede ao núcleo comum sem contrato e testes.
4. Só depois comparar os comandos HLE individualmente e decidir quais unidades podem entrar no Aceris-Core sem substituir estados, eventos, memória ou dispatchers existentes.

**Regra de aceitação:** um arquivo pequeno que apenas registra nomes de comandos, retorna sucesso ou encaminha a outra classe não conta como componente pronto. A unidade só pode avançar no inventário quando sua lógica efetiva, dependências, licença por arquivo e comportamento de erro estiverem identificados.


## Auditoria detalhada — PTM/MCU (revisão de 20/12/2026)

Esta seção refina a triagem da família PTM a partir das tabelas de comandos e dos métodos presentes nos arquivos da revisão RF fixada. A classificação distingue lógica efetiva, comandos com handler nulo e endpoints que só precisam ser roteados para uma lógica Aceris já existente.

### Matriz de comandos por endpoint

| Endpoint | Azahar RF: comandos com handler funcional identificado | Situação atual no Aceris | Decisão |
|---|---|---|---|
| `ptm:play` | Comandos comuns `0x0005–0x0008`, `0x000B–0x000C`; histórico `0x0807–0x080B` e vários comandos de alarme/pedômetro são nulos. | Roteado para `ServiceSessionKind::PtmPlay`, com as consultas comuns ativas. | Roteamento integrado; `GetSystemTime` é rejeitado neste endpoint, conforme a tabela. |
| `ptm:gets` | Comandos comuns `0x0005–0x0008`, `0x000B–0x000C`, além de `GetSystemTime` (`0x0401`). | Roteado para `ServiceSessionKind::PtmGets`; `GetSystemTime` usa o relógio compartilhado e só responde neste endpoint. | Roteamento integrado; testes validam que 0x0401 é rejeitado em `ptm:play`. |
| `ptm:sets` | `SetSystemTime` (`0x0001`) consta na tabela RF, mas o handler está nulo. | Continua endpoint de stub aberto, sem responder como operação concluída. | Estado correto; manter sem sucesso fictício enquanto a própria referência não fornecer handler funcional. |
| `ptm:sysm` / `ptm:s` | Consultas comuns, `CheckNew3DS` (`0x040A`), flags do sistema e os quatro handlers LED `0x0801–0x0804`. Comandos de suspensão/reinício/wakeup e parte do histórico permanecem com handler nulo. | `ptm:sysm` atende as consultas e conecta os quatro comandos ao novo estado `McuRtc` do Aceris. | LED lógico e status integrados; saída RGB em frontend, input físico de bateria, MCU HWC e persistência continuam parciais. |

### Unidade funcional de LED e suas dependências

Os quatro comandos confirmados na tabela do serviço PTM são:

| Comando | Nome | Implementação RF identificada | Dependência |
|---|---|---|---|
| `0x0801` | `SetInfoLEDPattern` | `Module::Interface::SetInfoLEDPattern` em `ptm.cpp` | Parser do padrão e serviço MCU RTC. |
| `0x0802` | `SetInfoLEDPatternHeader` | `Module::Interface::SetInfoLEDPatternHeader` em `ptm.cpp` | Cabeçalho de temporização/repetição e serviço MCU RTC. |
| `0x0803` | `GetInfoLEDStatus` | `Module::Interface::GetInfoLEDStatus` em `ptm.cpp` | Estado corrente e conclusão do padrão mantidos pelo RTC. |
| `0x0804` | `SetBatteryEmptyLEDPattern` | `Module::Interface::SetBatteryEmptyLEDPattern` em `ptm.cpp` | Estado de padrão de bateria crítica no RTC. |

O comportamento animado não está completo apenas com os quatro handlers IPC: `mcu_rtc.cpp` contém a estrutura de padrão RGB, estado de interpolação/repetição e atualização periódica do estado de LED. Esse módulo utiliza o escalonador de tempo do upstream. Portanto, a unidade lógica a inventariar é **PTM LED + estado MCU RTC + atualização por tempo**, e não somente `ptm.cpp`.

A classe `mcu_hwc.cpp` é outro serviço. Aceris agora registra `mcu::HWC` e implementa GetBatteryVoltage (estimativa), GetBatteryLevel (bucket percentual) e SetInfoLEDPattern (encaminhado ao mesmo McuRtc). Read/WriteRegister, GetInfoRegisters, power/Wi-Fi/camera/3D LEDs, volume, RTC e firmware seguem nulos na referência e sem handler no Aceris. Não classificar o endpoint como hardware MCU completo.

### Proveniência e licença dos arquivos PTM/MCU consultados

Os cabeçalhos foram verificados individualmente no commit RF fixado:

| Arquivos | Cabeçalho de licença observado |
|---|---|
| `ptm.cpp`, `ptm.h` | GPLv3-or-later |
| `ptm_sysm.cpp` | GPLv3-or-later |
| `ptm_sysm.h` | GPLv2-or-later |
| `ptm_play.cpp/.h`, `ptm_gets.cpp/.h`, `ptm_sets.cpp/.h` | GPLv2-or-later |
| `mcu_hwc.cpp/.h`, `mcu_rtc.cpp/.h` | GPLv3-or-later |

Os avisos de autoria/licença não podem ser removidos caso algum arquivo seja licitamente incorporado no futuro. O repositório Aceris declara GPL-3.0-or-later; mesmo assim, cada arquivo importado precisa manter o aviso exato e sua proveniência. Este inventário não realiza cópia de código upstream.

### Próxima unidade a analisar: IR

A família PTM não deve bloquear o restante do inventário. Depois de registrar a unidade LED/RTC como candidata e as rotas `ptm:play`/`ptm:gets` como lacunas de serviço, a próxima comparação é `ir:u`. A análise deve começar por `ir_u.cpp/.h` e seguir para `ir_user.cpp/.h`, separando a lógica de buffer/eventos de qualquer backend físico de periférico. `ir_rst` e `extra_hid` são componentes relacionados, mas não devem ser presumidos equivalentes.

**Resultado desta revisão:** nenhum código executável do Aceris foi substituído ou conectado. A fase permanece extração/inventário; a unidade PTM/MCU candidata está delimitada por funções, arquivos, dependências e avisos de licença.


## Auditoria detalhada — IR e entradas auxiliares (20/12/2026)

A família IR foi comparada em três caminhos separados. Os resultados não justificam importar um serviço IR inteiro.

### `ir:u`: a fonte upstream também está vazia

Em `src/core/hle/service/ir/ir_u.cpp`, a revisão RF registra comandos como Initialize, Shutdown, envio/recepção de transferência, taxa de bits, estado do LED IR e eventos. Contudo, **todos os handlers da tabela consultada são nulos**. O arquivo registra a interface, mas não fornece a implementação operacional que falta no Aceris.

**Decisão:** não elegível como componente funcional pronto. Não contar os 18 nomes de comandos como 18 funções disponíveis.

### `ir:USER`: implementação parcial e sobreposição com o Aceris

A revisão RF possui lógica real em `src/core/hle/service/ir/ir_user.cpp`, além de `extra_hid.cpp/.h`. Os handlers funcionais identificados no endpoint incluem finalização, solicitação de conexão, desconexão, obtenção dos três eventos, inicialização do bloco compartilhado, envio de dados e liberação dos dados recebidos. A própria tabela RF ainda mantém diversos comandos como handlers nulos.

O Aceris já implementa no dispatcher `dispatch_ir_user_request`:
- `InitializeIrNopShared` (0x18), inicializando o cabeçalho do bloco compartilhado;
- `FinalizeIrNop` (0x02);
- `RequireConnection` (0x06) e `Disconnect` (0x09), mantendo o perfil sem periférico conectado;
- `GetReceiveEvent`, `GetSendEvent` e `GetConnectionStatusEvent` (0x0A–0x0C), com eventos próprios do núcleo.

As diferenças restantes são `InitializeIrNop` (0x01) e os comandos de consulta de estado/tamanho que permanecem nulos na tabela upstream. Em 23/12/2026, Aceris acrescentou respostas próprias para `SendIrNop` (0x0D) e `ReleaseReceivedData` (0x19), limitadas ao perfil sem periférico: o static buffer é validado e o envio retorna InvalidState; liberar zero pacotes é um no-op, liberar mais retorna NoData. O arquivo `ir_user.cpp` também depende do caminho `ExtraHID` e dos objetos de memória/evento do kernel upstream; não é um arquivo autocontido.

**Decisão:** candidato de comparação funcional, mas não importar o endpoint completo. Só os métodos confirmados como ausentes e úteis ao perfil sem periférico devem permanecer na lista de integração.

### `ir:rst`: componente já existente no Aceris

O Aceris já possui `crates/aceris-core/src/ir_rst.rs`, com cabeçalho e anel de oito entradas de 0x98 bytes, botões ZL/ZR, direções do C-stick, acréscimos/remoções e timestamps. O dispatcher já cria a memória compartilhada e o evento, implementa GetHandles/Initialize/Shutdown e publica amostras usando o estado de entrada.

Esse módulo registra proveniência anterior do Azahar e informa que o caminho de callbacks de temporização, serialização e hooks de movie não foi portado. O upstream RF `ir_rst.cpp` acrescenta atualização periódica por CoreTiming e recarga de dispositivos de entrada, mas depende do kernel, HID, configurações globais, estado de movie e escalonador de tempo.

**Decisão:** não importar outro IR_RST. O próximo trabalho, depois do inventário, deve ser comparar as regras temporais e os casos de borda do ring existente. A implementação Aceris é a proprietária atual do buffer e do estado guest.

### ExtraHID / Circle Pad Pro

`src/core/hle/service/ir/extra_hid.cpp/.h` contém tratamento de pedidos de polling de HID e leitura de calibração, com atualizações periódicas e entrada analógica/botões. Não foi identificado no núcleo Aceris um módulo ExtraHID equivalente separado. A unidade, porém, é opcional para compatibilidade com acessórios e depende de entrada, temporização e transporte IR; não é requisito para a inicialização básica da maioria dos jogos.

**Decisão:** registrar como candidato de prioridade baixa e manter separado do caminho principal de IR. Não tratar `ir_user.cpp` como prova de que o Circle Pad Pro está completo sem a dependência ExtraHID.

### Proveniência e licenças dos arquivos IR

Cabeçalhos consultados na revisão RF:

| Arquivos | Licença observada |
|---|---|
| `ir_u.cpp/.h`, `ir_user.cpp/.h`, `ir_rst.cpp/.h`, `extra_hid.cpp/.h` | GPLv2-or-later |

A implementação Aceris existente em `ir_rst.rs` tem proveniência registrada em `docs/AZAHAR_PROVENANCE.md`; ela não deve ser substituída por uma segunda cópia upstream. Qualquer contribuição futura deve manter sua autoria e proveniência próprias.

### Resultado da trilha IR

1. `ir:u`: sem handlers funcionais prontos na revisão RF.
2. `ir:USER`: Aceris já cobre a inicialização compartilhada, conexão offline, eventos e, desde 23/12/2026, as respostas offline de `SendIrNop`/`ReleaseReceivedData`. `InitializeIrNop`, recepção de pacotes e ExtraHID continuam ausentes; não classificar o endpoint como completo.
3. `ir:rst`: já implementado no Aceris; comparar temporização e recarga de dispositivos, sem duplicar o buffer.
4. ExtraHID: componente separado e opcional, prioridade baixa.
5. Dependências de kernel, memória compartilhada, eventos, HID e CoreTiming impedem uma transposição direta de arquivos inteiros.

**Resultado desta revisão:** nenhum código executável foi copiado, substituído ou conectado. A fase continua sendo inventário, com PTM/MCU e IR delimitados por unidades, dependências e licenças.


## Auditoria dos endpoints restantes — HLE e conectividade (20/12/2026)

A lista abaixo fecha a triagem dos endpoints `Unsupported` que ainda não tinham comparação por handler. A presença de um endpoint no serviço upstream não foi tratada como prova de implementação.

### Serviços sem código operacional pronto na revisão RF

| Endpoint Aceris | Fonte Azahar RF | Evidência do estado upstream | Decisão |
|---|---|---|---|
| `gsp::Lcd` | `src/core/hle/service/gsp/gsp_lcd.cpp/.h` | Todos os comandos listados — brilho, backlight, LED e vendor — estão com handler nulo. | Não há função pronta para extrair. |
| `nim:aoc` | `src/core/hle/service/nim/nim_aoc.cpp/.h` | Os oito comandos registrados estão com handler nulo. | Não há implementação de AOC pronta para importar. |
| `qtm:u` | `src/core/hle/service/qtm/qtm_u.cpp/.h` | Os dois handlers são nulos. `qtm:s` tem uma função que apenas devolve um bloco zerado e é explicitamente marcada como stubbed. | Não há rastreamento de cabeça funcional pronto. |
| `mvd:STD` | `src/core/hle/service/mvd/mvd_std.cpp/.h` | Todos os comandos registrados, inclusive inicialização e processamento de NAL units, têm handlers nulos. | Não há decoder de vídeo pronto nesse endpoint. |
| `pxi:dev` | `src/core/hle/service/pxi/dev.cpp/.h` | Todos os comandos de Host I/O, MIDI e SPI estão com handlers nulos. | Não há implementação de host I/O/MIDI/SPI pronta. |

Esses grupos não devem consumir tempo de extração nesta revisão: não contêm funções operacionais que preencham as lacunas do Aceris.

### SSL: somente inicialização e geração aleatória

A implementação `src/core/hle/service/ssl/ssl_c.cpp` contém handlers para `Initialize` (sucesso de inicialização sem contexto TLS) e `GenerateRandomData` (preenchimento de buffer mapeado por OpenSSL RAND). Os comandos de criação de contexto, cadeia de certificados, conexão, leitura e escrita TLS estão nulos.

**Decisão:** registrar geração aleatória como função auxiliar isolada, caso o núcleo venha a precisar de um contrato de RNG guest. Não importar o serviço SSL como se fornecesse TLS: ele não fornece.

### HTTP: implementação real, mas não módulo autônomo

`src/core/hle/service/http/http_c.cpp/.h` contém código operacional para ciclo de vida de requisições, contexto, cabeçalhos, POST, espera/recepção de resposta, status HTTP, certificados e substituição de URL. Parte dos comandos ainda está marcada como nula (por exemplo, configurações de proxy/autorização e partes da cadeia de certificados).

As dependências incluem cliente HTTP externo, tratamento SSL, Crypto++, sistema de arquivos/configuração, contexto do sistema, memória mapeada, eventos e execução assíncrona. O serviço pressupõe um runtime de rede e TLS que o Aceris ainda não expõe como infraestrutura guest completa.

**Decisão:** candidato de grande porte para uma fase futura de conectividade, não para o primeiro fechamento do núcleo local. Não deve ser adicionado isoladamente nem confundido com a existência de um stack TCP/IP guest.

### NWM/UDS: implementação funcional de multiplayer local

`src/core/hle/service/nwm/nwm_uds.cpp/.h` possui handlers reais para inicialização, criação/encerramento de rede, conexão, desconexão, status, informações de nós, beacons, envio/recepção de pacotes, bind/unbind e dados de aplicação. Alguns comandos continuam nulos.

A implementação depende de `network/` (pacotes, salas/membros, sockets e transporte), CFG, memória compartilhada, kernel/eventos, CoreTiming, criptografia e estado de rede por sessão. É um subsistema completo e acoplado, não uma pequena função HLE.

**Decisão:** manter como pacote de extração próprio, com dependências fechadas antes de qualquer movimentação. A prioridade de compatibilidade é posterior à execução offline básica; não ligar sockets ou salas ao núcleo durante a fase de inventário.

### DLP: implementação real com dependência direta de UDS

Os caminhos `dlp:SRVR`, `dlp:CLNT` e `dlp:FKCL` têm lógica operacional distribuída por `dlp_base.cpp`, `dlp_srvr.cpp`, `dlp_clt_base.cpp`, `dlp_clnt.cpp`, `dlp_fkcl.cpp` e seus headers. A lógica abrange anúncio, descoberta, estados de servidor/cliente, envio de dados, fragmentação, verificação/criptografia e distribuição de conteúdo.

As dependências incluem NWM/UDS, CFG, AM, FS, RomFS, AES, memória compartilhada, eventos, CoreTiming e tarefas/threads. Isso confirma uma unidade completa de comunicação local, mas não uma peça independente que possa ser conectada antes do subsistema NWM.

**Decisão:** manter DLP junto da trilha de multiplayer local, e não extrair cada endpoint como um módulo separado.

### Resultado consolidado dos endpoints originalmente classificados como Unsupported

| Grupo | Situação na fonte RF | Próxima ação |
|---|---|---|
| PTM `play/gets/sets` | Rotas comuns reutilizam handlers já existentes; `sets` tem handler nulo; PTM LED em `sysm` é funcional. | Preservar para futura fase de roteamento e unidade LED/MCU. |
| `ir:u` | Todos os handlers nulos. | Nenhuma extração funcional. |
| `nim:aoc` | Todos os handlers nulos. | Nenhuma extração funcional. |
| `gsp::Lcd` | Todos os handlers nulos. | Nenhuma extração funcional. |
| `qtm:u` | Todos os handlers nulos. | Nenhuma extração funcional; QTM:S é apenas stub. |
| `mvd:STD` | Todos os handlers nulos. | Nenhuma extração funcional. |
| `pxi:dev` | Todos os handlers nulos. | Nenhuma extração funcional. |
| `ssl:C` | Inicialização e RNG; TLS não implementado. | Só considerar RNG como utilitário. |
| `http:C` | Serviço HTTP operacional parcial/majoritário, com dependências de rede e TLS. | Pacote futuro de conectividade. |
| `nwm::UDS` | Multiplayer local operacional com alguns comandos nulos. | Pacote próprio, depende de rede/kernel/CFG. |
| `dlp:SRVR/CLNT/FKCL` | Distribuição local funcional em conjunto com UDS, com alguns recursos não implementados. | Pacote próprio subordinado a NWM/UDS. |

**Conclusão da varredura:** dos endpoints `Unsupported`, há três famílias maiores com lógica operacional de interesse (HTTP, NWM/UDS e DLP), uma unidade local PTM LED/MCU e um utilitário SSL de geração aleatória. Os demais endpoints auditados não fornecem código funcional pronto na revisão selecionada. Essa classificação encerra a triagem inicial dos 15 endpoints; ainda não é uma declaração de que todas as dependências de cada pacote foram auditadas em profundidade.




A especificação completa da unidade Dynarmic, incluindo a revisão do submódulo, dependências, proveniência, requisitos do scheduler e matriz de validação, está em [docs/DYNARMIC_EXTRACTION_MANIFEST.md](DYNARMIC_EXTRACTION_MANIFEST.md). A auditoria do DSP HLE, CSND, AAC e das lacunas de saída de áudio está em [docs/AUDIO_EXTRACTION_MANIFEST.md](AUDIO_EXTRACTION_MANIFEST.md).

## Auditoria de aceleração da CPU ARM (20/12/2026)

A comparação da CPU é diferente dos endpoints HLE: o Aceris já tem execução rápida por blocos, mas não gera código de máquina host. Isso precisa ser distinguido de JIT para não duplicar trabalho nem declarar uma otimização existente como ausente.

### Estado atual do Aceris

A CPU Rust tem:
- interpretação precisa ARM/Thumb em `cpu/arm.rs` e `cpu/thumb.rs`;
- cache de decodificação em `cpu/decode_cache.rs`;
- blocos seguros de instruções imutáveis em `cpu/block_cache.rs`;
- representação interna própria em `cpu/ir.rs`;
- caminho `Arm11Core::run_fast` e execução de blocos via `execute_ir`.

O cache valida a identidade do backing e a continuidade do código, limita blocos quando encontra instruções que exigem execução precisa e retorna ao caminho normal quando não consegue provar que o código é imutável. Portanto, o Aceris já possui um **interpretador otimizado com cache de IR**, mas o bloco não é compilado em instruções nativas x86-64/ARM64. Essa diferença é a lacuna de desempenho que o caminho Dynarmic poderia preencher.

### Alternativas identificadas no Azahar RF

| Backend | Código RF | O que entrega | Dependências e riscos | Adequação à extração |
|---|---|---|---|---|
| FastInterp | `src/core/arm/fastinterp/fastinterp.cpp`, `fastinterp_decode.cpp`, `fastinterp.h`, `fastinterp_cache.h`, `fastinterp_types.h`, `fastinterp_flags.h` e handlers `.inc` | Interpretador ARM/Thumb com cache de blocos, decodificação prévia, fusão de instruções e despacho direto por computed-goto. Não é JIT de código host. | Usa estado de CPU próprio, PageTable, MemorySystem, CoreTiming, SVC e integrações de thread/kernel do Azahar. Computed-goto exige compilador/ABI compatível. | Pode ser estudado como backend alternativo, mas sobrepõe o cache/IR Rust existente. Não importar a unidade completa antes de comparar semântica e custo de troca de contexto. |
| Dynarmic | `src/core/arm/dynarmic/arm_dynarmic.cpp/.h`, callbacks, CP15, exclusive monitor, tick counts e JIT code cache | JIT A32 real, com compilação de blocos ARM para código host e caches de código. | Depende do submódulo externo `externals/dynarmic` e de callbacks específicos para memória, CP15, exclusivas, interrupções, timing, SVC, processos e page tables. O estado JIT não é o estado `Arm11Core` do Aceris. | **Maior candidato de desempenho**, mas precisa ser tratado como backend opcional independente, com contrato explícito de estado e memória. Não é um arquivo drop-in. |
| Native Code Execution (NCE) | `src/core/arm/nce/arm_nce.cpp`, `nce_host.cpp`, `nce_session.cpp`, `nce_support.cpp`, `runner/runner.c`, `runner_asm.S` | Execução host nativa de código ARM guest quando as condições de plataforma permitem, com fallback para o JIT. | Acoplamento profundo a AArch64/Linux, chamadas de sistema, futex, mmap, sinais, runner C/assembly, permissões de memória, processos e threads. Não é portável a desktop x86-64. | Não é prioridade para o núcleo comum. Considerar apenas em uma trilha Android ARM64 separada, após o contrato Dynarmic. |

### Decisão para a arquitetura Aceris-Core

1. Preservar `Arm11Core`, `DecodeCache`, `BlockCache` e a execução IR atuais como backend de referência e fallback preciso.
2. Não importar FastInterp completo como se fosse JIT: sua função é acelerar interpretação, mas há sobreposição direta com o cache/IR já existente.
3. Considerar Dynarmic como primeira unidade de aceleração nativa, após fechar a revisão do submódulo, licença, fontes de build e interface de callbacks.
4. Manter NCE fora do núcleo multiplataforma comum; sua execução depende do host Android/AArch64 e de recursos específicos do sistema operacional.
5. Antes de ativar qualquer backend novo, definir como sincronizar registradores ARM, CPSR/SPSR, VFP, CP15, MMU/TLB, exceções, interrupções, ciclos e cache de instruções com o estado que o Aceris já mantém. Sem isso, haveria dois estados de CPU divergentes dentro do mesmo console.

**Resultado da comparação:** o próximo candidato de performance é Dynarmic, não FastInterp. Nenhum backend foi integrado ou executado nesta revisão. O inventário identifica o ganho possível e o contrato necessário sem substituir o executor atual.


## Atualização — IR:USER no perfil sem periférico (23/12/2026)

O commit do Aceris `4ceb47254e4c20d239a33341bcffe9e0ef61e438` acrescenta dois handlers IPC independentes em Rust:

- `SendIrNop` (0x0D): exige o parâmetro de tamanho, uma tradução static-buffer correspondente e uma leitura válida da faixa guest. Como não há periférico conectado, retorna o código de InvalidState do módulo IR (`0xC8A1_0C0D`) em vez de fingir transmissão bem-sucedida.
- `ReleaseReceivedData` (0x19): só fica disponível depois de `InitializeIrNopShared`; liberar zero pacotes responde sucesso e uma contagem positiva responde NoData (`0xC881_0FEF`), pois o buffer de recepção está vazio neste perfil.

Os testes exercitam os comandos através do IPC da thread guest, incluindo evento de conexão e cabeçalho de memória compartilhada já existentes. Isso fecha a semântica de erro/empty-queue no modo offline, **não** implementa o transporte IR, `InitializeIrNop`, ReceiveIrnop ou ExtraHID. Referência: Azahar-RF `src/core/hle/service/ir/ir_user.cpp`, revisão `c6b535df8e9e157a91fa0f82ff7ab5872749cd73`, cabeçalho GPL-2.0-or-later; comportamento reexpresso em Rust, sem copiar fonte.


## Atualização — GSP ResetGpuCore e VRAM system area (23/12/2026)

O commit `fc9f8943c96b58c6a02ad3580ce87569b97d179c` adicionou os handlers GSP 0x19, 0x1A e 0x1B; o commit `93a5a27d27ff988b7084692608cba0d9ef8b914e` acrescentou testes dedicados.

- **ResetGpuCore (0x1B):** valida o direito de renderização; ao aceitar, ativa a apresentação preta e força a reaplicação dos dois framebuffers no próximo VBlank. Não executa reset completo do PICA porque o próprio `DoResetGpuCore` da referência deixa o reset de baixo nível como TODO.
- **SaveVramSysArea (0x19):** verifica a flag de relay queue bit 0, salva a máscara de bancos do estágio 0, copia Top Left/Top Right/Bottom às áreas reservadas e salva a máscara do estágio 1.
- **RestoreVramSysArea (0x1A):** verifica a mesma flag e restaura o estágio 1 e depois o estágio 0, além de reinstalar os metadados de framebuffer anteriores.
- **Testes:** cobrem máscaras de banco, preservação de bancos não selecionados, payload real de framebuffer, metadados, ordem de restore, permissão ausente e ausência de direito em ResetGpuCore.

**Estado naquela revisão:** o Aceris ainda respondia à IPC no mesmo despacho. Esta diferença foi fechada em 23/12/2026 pelo commit `2ef07bef3ef389fbabbd771b33da22a545594ce8`, que suspende a thread ARM11 e só escreve a resposta/aplica wake após o VBlank. Veja a atualização seguinte. Nenhuma medição ou teste em hardware foi concluído naquela revisão.


## Atualização — GSP IPC/VBlank e PTM MCU fallback (23/12/2026)

- **GSP 0x19/0x1A:** a diferença temporal foi fechada no caminho Aceris. `dispatch_gsp_request` suspende a thread ARM11 e registra `PendingGspVramSysAreaRequest`; após os dois LCD swaps em VBlank, o core escreve o resultado IPC e acorda a thread. Commit de implementação: `2ef07bef3ef389fbabbd771b33da22a545594ce8`; teste guest/IPC: `62846c1deca91b2b69ce85f6576de80ecd4b8a65`.
- **PTM 0x0801–0x0804:** o antigo fallback `ResultUnknown` foi substituído pelo motor RTC em Rust (`services/mcu.rs`) e por respostas guest IPC conectadas a esse estado. O Aceris decodifica o padrão de 0x64 bytes, aplica interpolação RGB/índice/repetição, devolve `GetInfoLEDStatus` e executa o padrão de bateria crítica sobre o tempo virtual. A implementação reproduz a cadência interna de 512 Hz usando a janela de quadro do modelo Aceris; não usa timer do host.
- **Escopo não concluído:** Android/desktop ainda não alimentam o nível real da bateria, nenhum frontend apresenta `info_led_color()` e o estado MCU/RTC ainda não entra nos save states. `mcu::HWC` cobre somente tensão estimada, nível em buckets e padrão LED; os demais comandos de registrador/periférico não estão implementados. Portanto o modelo lógico PTM/RTC é parcial, não hardware MCU completo.


## Atualização — GSP Performance Log (23/12/2026)

Os comandos 0x11/0x12 foram implementados em `GspPerformanceRecorder`, no commit `f1e63d49b0fb480eca952365384c5cc2efd81787`. O registrador é reiniciado quando habilitado, congela quando desabilitado e devolve o resultado mais sete pares delta/sum no formato de GetPerfLog. A ligação de IRQ atualiza PDC0/PDC1 usando 16.713.680 ns, derivados do clock oficial do ARM11 (268.111.856 Hz / 4.481.136 ticks). PSC/PPF/P3D/DMA retornam zero até haver modelo temporal desses dispositivos.

A base de tempo foi corrigida no commit `858e2aabe53445d2d517af5ae30e9bbefa330488`. Os testes conferem reset/freeze/soma, resposta IPC, ordem dos campos e a conexão real com a entrega de PDC0/PDC1. Ainda não existe benchmark ou validação de hardware para este log.


## Atualização — RTC LED implementado no core (23/12/2026)

A lacuna de padrão/status LED registrada na auditoria anterior foi fechada no core Aceris. O novo `crate::services::mcu::McuRtc` reproduz o estado de padrão RGB e a interpolação usados pelo Azahar, avançando por ticks de 512 Hz derivados do tempo virtual de cada quadro. Os quatro comandos PTM agora operam no estado RTC; o nível de bateria também é uma estrutura compartilhada entre PTM, shared page e padrão de bateria crítica.

A comparação foi feita com `src/core/hle/service/mcu/mcu_rtc.cpp`, Azahar `47578f8e8a46557774abd4d3b50d8b60d27ba694`, GPL-3.0-or-later. A implementação Aceris foi escrita independentemente em Rust. O motor lógico não significa que exista MCU HWC completo: bateria física do host, renderização do LED na UI, saída física e save-state do RTC permanecem tarefas abertas.

## Atualização — roteamento distinto dos serviços PTM (23/12/2026)

Aceris agora representa `ptm:u`, `ptm:play` e `ptm:gets` com tipos diferentes em `ServiceSessionKind`. Assim, um comando que a fonte registra somente em `ptm:gets` não é atendido por `ptm:play`. O comando 0x0401 responde com GetSystemTime somente em gets; comandos nulos de alarme/pedômetro deixam de receber sucesso genérico. `ptm:sets` permanece aberto como stub sem handler ativo, porque seu único comando SetSystemTime também está marcado nulo na revisão Azahar consultada.

Os testes novos cobrem o tipo de sessão de cada porta, a resposta de GetSystemTime em gets e sua rejeição em play, além da rejeição explícita dos comandos de alarme/pedômetro sem handler. Proveniência: Azahar `ptm_play.cpp`, `ptm_gets.cpp`, `ptm_sets.cpp`, revisão `47578f8e8a46557774abd4d3b50d8b60d27ba694`, GPL-2.0-or-later.


## Atualização — MCU::HWC (23/12/2026)

Aceris agora expõe o endpoint `mcu::HWC` por `ServiceSessionKind::McuHwc` e implementa os três handlers ativos na tabela Azahar da revisão consultada:

- 0x0004 `GetBatteryVoltage`: estima 3,4–3,9 V a partir do bucket de bateria e soma 0,2 V quando `charging` está ativo; converte para o valor de referência 0–255.
- 0x0005 `GetBatteryLevel`: converte os cinco buckets do modelo Aceris em 5%, 10%, 25%, 50% e 100%. Não é a capacidade física do dispositivo host.
- 0x000A `SetInfoLEDPattern`: lê o payload completo de 0x64 bytes e entrega ao mesmo `McuRtc` usado por `ptm:sysm`.

Teste `mcu_hwc_queries_follow_battery_state_and_set_the_same_led_pattern` verifica as três respostas e a alteração da cor do RTC. A fonte `mcu_hwc.cpp` tem licença GPL-3.0-or-later e foi usada como referência de protocolo/semântica, sem transposição de código.
