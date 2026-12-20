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
