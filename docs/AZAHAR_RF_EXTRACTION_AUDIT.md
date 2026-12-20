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
| `SetLcdForceBlack` (0x0B) | Verifica o direito de GPU e aplica preenchimento preto no estado de cor do GPU. | O Aceris aceita o comando, mas ainda não aplica o efeito na saída LCD. | Lacuna confirmada. Candidato para uma unidade complementar; dependência explícita: contrato de color-fill do GPU/LCD Aceris. |
| `TriggerCmdReqQueue` (0x0C) | Processa a fila GX do cliente com direito de GPU. | O Aceris já despacha a fila GX, verifica direitos e executa os comandos suportados. | Equivalente existente. |
| `SetDisplayTransfer`, `SetTextureCopy`, `SetMemoryFill` (0x0D–0x0F, interface IPC GSP) | Os três handlers IPC do upstream chamam `Unsupported`. | O Aceris implementa essas operações no formato de comandos da fila GX: transferência, cópia de textura e preenchimento de memória. | Não copiar os handlers IPC upstream; eles não contêm a implementação procurada. |
| `SetAxiConfigQoSMode` (0x10) | Apenas aceita o parâmetro e registra que o recurso está stubbed. | O Aceris também aceita sem modelar registradores AXI/QoS. | Sem componente pronto para importar. |
| `SetPerfLogMode` / `GetPerfLog` (0x11–0x12) | Implementados por um registrador que acumula tempo por tipo de interrupção. | Não há comando ou estrutura equivalente no dispatcher GSP atual. | Candidato confirmado e relativamente isolável: registrador de desempenho + ligação aos pontos de emissão de IRQ. É diagnóstico, não prioridade para compatibilidade de jogos. |
| `RegisterInterruptRelayQueue`, `UnregisterInterruptRelayQueue` e direitos (0x13–0x17) | Implementados com estado por sessão e gerenciamento de clientes. | O Aceris já tem registro de cliente, relay queue, aquisição, espera, transferência e liberação de direitos. | Não importar uma segunda implementação de sessão/concorrência. |
| `ImportDisplayCaptureInfo` (0x18) | Retorna os descritores atuais dos framebuffers superior e inferior, incluindo endereços, formato e stride. | O Aceris responde com oito palavras zeradas; portanto, ainda não fornece os metadados reais de captura. | Lacuna confirmada. Candidato funcional; dependências: metadados de framebuffer por cliente e estado LCD já mantidos pelo Aceris. |
| `SaveVramSysArea` / `RestoreVramSysArea` (0x19–0x1A) | Implementados com verificação de permissão e rotina de backup/restauração de regiões de VRAM e framebuffers. | O Aceris aceita os dois comandos sem salvar nem restaurar estado. | Lacuna confirmada. Candidato de prioridade média; precisa de uma unidade de backup de VRAM e de limites de memória validados. |
| `ResetGpuCore` (0x1B) | Implementação parcial: exige direito de GPU e ativa o estado de tela preta; o próprio upstream ainda deixa os detalhes de reset de baixo nível como TODO. | Não há tratamento equivalente completo no dispatcher do Aceris. | Candidato parcial, não deve ser anunciado como reset de hardware completo. |
| `SetLedForceOff` (0x1C) | Stub que retorna sucesso. | Aceitação sem estado de LED. | Não elegível como código funcional pronto. |
| `SetTestCommand` (0x1D) | Chama `Unsupported`. | Sem handler equivalente. | Não elegível. |
| `SetInternalPriorities` (0x1E) | Valida prioridades, mas o efeito de prioridade permanece stubbed. | O Aceris aceita o comando sem aplicar prioridades. | Diferença pequena de validação; registrar para compatibilidade, não tratar como subsistema pronto. |
| `StoreDataCache` (0x1F) | No-op documentado no upstream. | Aceito como no-op. | Nenhum ganho de extração. |

**Prioridade GSP resultante:** primeiro preservar o caminho GX e os estados já implementados; em seguida catalogar, como unidades distintas, (1) metadados de captura de framebuffer, (2) backup/restauração da área de VRAM, (3) color-fill de LCD e reset parcial do GPU e (4) registro de desempenho. A ordem de integração será decidida somente após encerrar o inventário. Os auxiliares que dependem de memória guest, GPU, LCD, sessões e permissões não são módulos autônomos só porque estão em um único arquivo C++.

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
| `SetInfoLEDPattern`, `SetInfoLEDPatternHeader`, `GetInfoLEDStatus`, `SetBatteryEmptyLEDPattern` (0x0801–0x0804) | Implementados e encaminhados ao estado MCU RTC/LED. | O Aceris não mantém estado equivalente nem atende os quatro comandos. | Candidatos confirmados, condicionados à existência de um contrato MCU/RTC e de tipos de padrão de LED no Aceris. |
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
