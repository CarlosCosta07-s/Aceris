# Arquitetura

## Visão geral

```
frontends/desktop ─┐
                   ├──► aceris-core ──► aceris-common
frontends/android ─┘
```

O núcleo concentra a emulação e não depende de janelas, áudio de saída ou interface gráfica. Os frontends são responsáveis por hospedar o núcleo, receber entrada, apresentar vídeo, reproduzir áudio e administrar o ciclo de vida da aplicação.

O fluxo de execução experimental é:

```
Frontend
  └── System
        ├── sessão/processo ARM11
        │     ├── CPU A32/Thumb
        │     ├── CP15 / MMU / TLB
        │     ├── VFPv2
        │     └── kernel HLE / SVC
        ├── memória física compartilhada
        ├── fila de comandos PICA200 / GX
        └── LCD / scanout das telas
```

`System::run_frame_with_budget` executa um orçamento determinístico de instruções, avança o relógio virtual, processa command buffers PICA200 pendentes e faz o scanout LCD. O orçamento não é ciclo-a-ciclo e o caminho gráfico ainda não executa uma cena completa de um jogo.

## Crates

| Crate | Responsabilidade |
|---|---|
| `aceris-common` | Tipos de erro e resultado compartilhados. |
| `aceris-core` | CPU ARM11, CP15/MMU, VFP, memória, loader, kernel inicial, GPU PICA200, LCD e sistema. |
| `aceris-desktop` | Binário de diagnóstico/autoteste e frontend gráfico experimental X11 com biblioteca de jogos e duas telas lado a lado durante a execução. |
| `aceris-android` | Biblioteca nativa Rust `cdylib` para Android; ainda não constitui um aplicativo Android completo. |
| `aceris-icongen` | Ferramenta Rust interna para gerar os ícones originais do projeto. |

O código atual do núcleo e dos frontends é majoritariamente Rust, conforme a implementação existente. A partir de 17/12/2026, a arquitetura deixa de exigir uma única linguagem: novos módulos podem usar a tecnologia mais adequada, sem reescrever o código Rust já existente.

## Política de linguagens e fronteiras

A escolha da linguagem é feita por subsistema. Rust continua mantido nos módulos atuais; C/C++, C#, Java, Kotlin ou outras linguagens podem ser usadas em novos componentes quando trouxerem uma vantagem técnica concreta, por exemplo em renderização, áudio, integração com APIs do sistema operacional, interface ou ferramentas.

As fronteiras entre módulos devem ser explícitas. Conforme o caso, usar FFI/ABI, JNI, bindings ou IPC, com contratos documentados para estruturas compartilhadas, ownership, alocação e liberação de memória, erros, concorrência e ciclo de vida. Não expor internals instáveis de uma linguagem como contrato permanente.

O PC e o Android podem ter implementações de host específicas e escritas em linguagens diferentes, desde que preservem os contratos de emulação e os resultados observáveis esperados. Testes de fronteira e de integração devem acompanhar cada novo componente multilíngue.

A regra detalhada de escolha, integração e proveniência está em [REGRAS_PARA_IA.md](REGRAS_PARA_IA.md).

O primeiro caminho de execução de homebrew agora passa pelo mesmo contrato do núcleo nos dois frontends: `System::load_executable_file` prepara executáveis 3DSX padrão e NCSD sem criptografia em uma sessão ARM11 compartilhada. O desktop usa esse contrato diretamente; o ABI Android o expõe por `aceris_system_load_executable_file`. A execução 3DSX já tem testes de integração sintéticos; ainda não há comprovação com um homebrew externo real. O desktop registra PC, CPSR e o motivo de parada do primeiro quadro; o ABI Android expõe PC/CPSR e permite recuperar a mensagem original de falhas de carregamento ou execução. Imagens NCSD criptografadas continuam exigindo chaves fornecidas explicitamente pelo host; o Aceris não as procura nem as armazena.

Da mesma forma, o ciclo de execução e o dispatcher SVC/IPC/GSP são implementados no `aceris-core`; os frontends PC e Android devem integrar e validar essas mesmas funções em paralelo, sem manter caminhos funcionais diferentes.

## CPU ARM11

O núcleo usa um interpretador para estados A32 e Thumb. O estado da CPU inclui CPSR, bancos de registradores para User/System, FIQ, IRQ, Supervisor, Abort e Undefined, além de SPSR nos modos de exceção.

A implementação inclui processamento de dados, desvios, transferências de memória, operações de bloco, multiplicações, instruções ARMv6 de mídia/DSP, exclusivas, CPS, SETEND, BKPT, SRS/RFE, WFI, BXJ no perfil Jazelle trivial/desabilitado e sinais IRQ/FIQ. Há testes diferenciais independentes para as 36 variantes de operações aritméticas paralelas e para as famílias DSP de meia palavra, produtos duplos, multiplicação por meia palavra, resultados altos e USAD8/USADA8. SRS usa o SP bancado do modo-alvo e respeita SCTLR.A/U para alinhamento; a entrada de exceções permanece opcional. CP15 WFI suspende a busca de instruções até IRQ/FIQ e o despertar respeita as máscaras do CPSR apenas para a tomada da exceção. O suporte é amplo, mas ainda não constitui uma implementação certificada de todas as codificações ARMv6/ARMv6K.

As falhas de instrução não implementada ou acesso inválido são reportadas explicitamente; não devem ser interpretadas como compatibilidade.

## CP15, MMU e TLB

O CP15 mantém MIDR, CTR, TLBTR, registradores de feature ARM11 PFR/DFR/MMFR/ISAR, registradores de controle, TTBR0/TTBR1, TTBCR, DACR, FCSE PID, CONTEXTIDR, registradores de fault e identificadores de thread.

A MMU implementa descritores curtos ARMv6 com seções, superseções e coarse page tables. No formato XP=1, aplica AP/APX/XN em páginas grandes e pequenas e rejeita descritores L2 type 0b11 como reservados. No formato legado XP=0, aplica um AP para seções, AP0–AP3 para subpáginas de páginas grandes/pequenas, regras S/R para AP=00 e extended-small-page de 4 KiB em coarse tables. O FCSE converte VAs abaixo de 32 MiB em MVAs antes do page walk e do TLB. Faults de tradução, domínio e permissão são encaminhados aos registradores de fault CP15.

O caminho de tradução usa um TLB unificado de software com correspondência por ASID e entradas globais. O CP15 c10 controla oito slots de lockdown por P/Victim; TLBIALL preserva esses slots, enquanto invalidações seletivas aplicam suas regras próprias. As operações CP15 c8 de invalidação global, por MVA+ASID, por ASID e por MVA ignorando ASID são aplicadas antes do próximo acesso da CPU. CP15 WFI (`c7,c0,4`) é reconhecido em MCR e suspende a execução; uma linha IRQ/FIQ acorda o core mesmo quando a interrupção está mascarada, mas a exceção só é tomada quando a máscara correspondente está limpa.

A região normal do TLB tem 64 entradas de software com substituição round-robin; os oito slots de lockdown são separados e explícitos. A substituição normal ainda não reproduz a associatividade de duas vias nem o algoritmo do hardware. Fine page tables e tiny pages são obsoletas no VMSAv6 e não fazem parte do alvo. Os atributos resolvidos pelo MMU alimentam as políticas de D-cache Normal cacheável, Normal bufferable e Device/Strongly Ordered. DMB/DSB drenam o write buffer; ISB ainda não altera fetch porque o core não tem pipeline/I-cache modelados. A geometria e o comportamento por backing são descritos em Memória; outer cache, temporização física e snooping multicore continuam pendentes.

## VFPv2

O estado VFP inclui registradores S0–S31 (com pares D), FPSCR, FPEXC, FPSID, MVFR0/MVFR1 e os registradores de contexto FPINST/FPINST2. MVFR0/MVFR1 são somente-leitura e refletem o perfil VFP11 modelado; FPEXC preserva os campos definidos EX/EN/FP2V/VECITR/INV/UFC/OFC/IOC, enquanto os campos SBZ são lidos como zero. FPINST e FPINST2 são privilegiados; FPINST inicia em 0xEE000A00 e FPINST2 usa zero determinístico no modelo, embora seu reset arquitetural seja UNPREDICTABLE. Há transferências entre registradores ARM e VFP, loads/stores escalares e múltiplos, operações aritméticas escalares, comparação, raiz quadrada e conversões.

As operações escalares consultam FPSCR.RMode e registram flags como IXC e UFC nos caminhos implementados. Um subconjunto de short vectors também está integrado: operações aritméticas de três operandos (VMLA/VMLS/VNMLA/VNMLS/VMUL/VNMUL/VADD/VSUB/VDIV) e operações de dois operandos (VMOV/VABS/VNEG/VSQRT) percorrem os quatro bancos circulares, aplicam wrap, suportam Fm escalar em bank 0 e respeitam a seleção escalar quando Fd está em bank 0. Combinações LEN/STRIDE fora da tabela do VFP11 são rejeitadas como imprevisíveis antes da seleção escalar/vetorial; comparações, conversões inteiras e conversões de precisão permanecem escalares independentemente do LEN/STRIDE. As formas legadas FLDMX/FSTMX para transferências de contexto double com contagem ímpar de words são aceitas e possuem teste de round-trip. A implementação ainda é parcial: o estado e os registradores de contexto necessários ao suporte a exceções estão modelados, mas o hardware não gera ainda o estado de bounce nem integra o tratamento de traps ao scheduler/pipeline. Casos extremos de precisão/subnormais também precisam de trabalho e validação independente. Não se deve inferir compatibilidade integral do VFPv2 a partir dos testes existentes.

## Memória e barramentos

A interface `Bus` define os acessos usados pela CPU. `FlatMemory` atende testes e bring-up. O modelo físico esparso atual inclui regiões iniciais de VRAM e os 128 MiB de FCRAM do modelo original.

O espaço de endereços do processo mapeia regiões de código, dados, BSS, heap, pilha e TLS. Aliases lineares de FCRAM podem compartilhar o mesmo backing físico observado pela CPU e pelo caminho DMA/GPU/LCD.

O processo ARM11 modela D-cache write-back de 16 KiB, quatro vias, 128 conjuntos e linhas de 32 bytes (512 linhas no total), com LRU aproximada. A tag é `(backing_id, line_offset)`, não VA: segmentos estáticos privados, heap dinâmico, Shared Memory e FCRAM físico recebem identidades estáveis; aliases virtuais e views do mesmo backing convergem para a mesma linha. Stores podem deixar linhas dirty sem alterar o backing; Store mantém a linha clean e enfileira writeback, Invalidate descarta sem writeback e Flush escreve e invalida. O write buffer FIFO tem oito entradas, guarda o destino de cada backing, coalesce stores contíguos e é drenado por DMB/DSB. A manutenção valida a faixa inteira antes de alterar linhas, inclusive faixas que cruzam limites; o unmap faz flush/drain antes de retirar a região e liberar a memória.
 
Processos distintos mantêm caches locais independentes, embora seus mapeamentos Shared apontem ao mesmo backing. O produtor deve limpar/publicar a escrita e executar a barreira; uma linha clean antiga no consumidor permanece stale até que o consumidor invalide sua própria faixa. A região privada MPCore do 3DS (`0x17E00000`) expõe o subconjunto SCU Control/Configuration, CPU Status e Invalidate All. O controle inicia em `0x1FFE`; somente o bit 0 habilita o SCU. `ACTLR.SMP` (bit 5) é refletido nos bits por CPU da configuração e a MMU só permite D-cache para páginas Normal Shared WBWA quando SMP e SCU estão habilitados. O Invalidate All é contabilizado, mas não manipula tag RAM: o runtime ainda executa um único core ARM11 e não implementa os caches dos dois CPUs nem snooping entre eles. Portanto isso implementa a regra de elegibilidade, não a coerência física multicore. A cadeia CPU → DMB/DSB → DMA/GPU → LCD continua exigindo publicação explícita; agentes externos não são coerentes com o SCU. A LCD lê somente bytes já comprometidos em `System::scanout_lcd`, sem drenar o write buffer. Outer cache, temporização física e arbitragem concorrente permanecem pendentes.

## Loader e formatos

O loader identifica e valida estruturalmente imagens NCSD, incluindo as partições usadas em contêineres `.3DS` e `.CCI`. Existem parsers e leitores parciais para NCCH, ExeFS, RomFS e CIA, além de rotinas de hash, AES e BLZ.

A presença de parser não representa suporte completo a um título. Assinaturas, todos os caminhos criptográficos, seleção/preparação de conteúdo e execução ponta a ponta ainda precisam ser validados. O projeto não inclui jogos, firmware ou chaves.

## Kernel e processos

A infraestrutura atual contém contextos ARM11 por thread, escalonamento cooperativo, TLS, objetos de sincronização e um subconjunto de SVCs. `CreateMemoryBlock` (0x1E) cria blocos anônimos zerados para SYSTEM/BASE ou backing compartilhado sobre uma faixa elegível do heap regular; `MapMemoryBlock` e `UnmapMemoryBlock` validam tipo de handle, permissões e mapeamento. Isso ainda não equivale à gestão completa de processos, regiões físicas ou objetos de kernel.

Os SVCs ARM11 `InvalidateProcessDataCache` (0x52), `StoreProcessDataCache` (0x53) e `FlushProcessDataCache` (0x54) estão conectados ao cache write-back da sessão para o pseudo-handle do processo atual (`0xFFFF8001`). A política efetiva deriva dos atributos resolvidos pelo MMU e do perfil do D-cache MP11: `Inner=00` e `Inner=10` bypassam o D-cache; `Inner=01` e `Inner=11` usam write-back/write-allocate (`Inner=11` é tratado como write-allocate pelo núcleo). `SCTLR.C=0` também desabilita o D-cache. Memória Normal não cacheável ainda pode usar o write buffer; Device e Strongly Ordered são síncronos e o bypassam. Com `SCTLR.TRE=0`, a matriz `TEX/C/B` de 32 combinações é testada conforme a tabela ARM11: `TEX=001, C=1, B=0` é reservado e `TEX=001, C=1, B=1` resolve para write-back/write-allocate. Com `TRE=1`, PRRR/NMRR são testados nos sete índices definidos pelo ARM11; o índice 6 usa campos reservados/implementation-defined e não é tratado como uma configuração portável. Para páginas Normal Shared WBWA, o D-cache só é habilitado quando `ACTLR.SMP` (bit 5) e `SCU Control[0]` estão ativos; em AMP ou com SCU desabilitado, o acesso usa a política Normal não cacheável. O bloco SCU está mapeado em `0x17E00000`, mas o modelo ainda não executa um segundo core, manutenção de tag RAM ou snooping multicore. Os atributos externos são preservados na tradução, mas o outer cache ainda não é modelado. I-cache independente e IMB permanecem pendentes.

O transporte IPC inicial já entra pelo caminho real do convidado: `SVC ConnectToPort` aceita `srv:`, `SVC SendSyncRequest` entrega o command buffer da TLS (`+0x80`) ao dispatcher comum do `System`, e a resposta volta à TLS e à thread que originou a chamada. O gerenciador exige `RegisterClient` antes de `GetServiceHandle("gsp::Gpu")`. Essa implementação cobre somente esse serviço e o fluxo mínimo necessário para registrar e remover uma fila GSP; não é um registry IPC geral, ainda não suporta sessões de processos independentes e não modela o ProcessId fornecido pelo kernel.

O GSP cria o bloco compartilhado do cliente, associa o event handle, e trata `RegisterInterruptRelayQueue`, `TriggerCmdReqQueue`, `UnregisterInterruptRelayQueue`, `TryAcquireRight`, `AcquireRight` e `ReleaseRight`. `AcquireRight` suspende threads ARM11 que aguardam; o handoff FIFO grava a resposta em cada TLS pendente e recoloca as threads no escalonador. A fila GX processa parcialmente `ProcessCommandList` e `MemoryFill`; neste último, os buffers de VRAM são preenchidos e a conclusão gera `PSC0`/`PSC1` na relay queue, com sinalização do event handle. Ainda faltam IPC genérico, multi-processo, outros serviços, tradução efetiva dos demais tipos de buffers/handles e o conjunto restante de comandos GSP.

## GPU PICA200 e LCD

A GPU possui banco inicial de registradores, parser PICA200, canais de command buffer, memória física esparsa e um modelo da GSP Interrupt Relay Queue. O dispatcher conectado ao IPC convidado processa `ProcessCommandList` (ID 0x01), `MemoryFill` (ID 0x02), `DisplayTransfer` (ID 0x03), `TextureCopy` (ID 0x04) e `FlushCacheRegions` (ID 0x05). `MemoryFill` suporta padrões de 16/24/32 bits em faixas de VRAM validadas. `TextureCopy` executa cópia raw contígua ou por linhas com gaps, valida todos os spans antes da escrita e emite PPF após concluir. `FlushCacheRegions` decodifica e percorre até três pares endereço/tamanho em ordem, exige rendering rights, ignora a primeira região de tamanho zero e interrompe o processamento das seguintes; uma faixa não mapeada também encerra o comando. `FlushCacheRegions` executa `FlushProcessDataCache` sobre cada região FCRAM mapeada; regiões VRAM, que não usam esse cache de dados, são apenas validadas. O comando interrompe a sequência na primeira região de tamanho zero ou inválida. A implementação de `ProcessCommandList` lê e valida os comandos na memória física/DMA e submete as escritas ao parser PICA200. Não há ainda pipeline PICA200 completa.

`RequestDMA`, `DisplayTransfer` e `TextureCopy` continuam parciais e síncronos; a arbitragem de busy, estados externos de hardware e temporização assíncrona continuam pendentes. A coerência CPU/GPU/DMA usa backing físico compartilhado e operações explícitas: o agente externo não invalida uma linha CPU automaticamente, e o guest precisa publicar dados de origem e invalidar destinos CPU stale. O scanout LCD lê o backing físico já comprometido e não executa barreiras em nome do guest. O caminho TextureCopy atual exige larguras de cópia iguais para origem e destino. A infraestrutura presente não constitui prova de compatibilidade com jogos.

Ainda faltam a execução real dos vertex shaders PICA200, decodificação e execução integrada de DRAWARRAYS/DRAWELEMENTS, fragment pipeline, texturas, blending, sincronização GSP/IPC e coerência de cache.

O LCD possui superfícies de saída e scanout físico dos framebuffers. `System::scanout_lcd` é o ponto explícito de leitura do backing físico; framebuffers ainda presos no cache/write buffer ARM11 não aparecem até que o guest os publique com as operações de manutenção e barreira apropriadas. O frontend X11 experimental apresenta as duas superfícies lado a lado durante o jogo: tela superior à esquerda e tela inferior à direita. A biblioteca do PC usa seu próprio canvas de interface; o Android calcula o layout a partir da orientação escolhida, empilhando as telas no modo vertical e colocando-as lado a lado no modo horizontal. O resultado PICA200 ainda não está integrado a uma pipeline gráfica completa, portanto essa apresentação não representa compatibilidade de jogos.

## Frontends e validação

- **Desktop:** o binário mantém diagnóstico/autoteste por linha de comando e possui uma janela experimental X11 no Linux. A janela reproduz a abertura original, apresenta a biblioteca compartilhada com movimento ambiente a 60 Hz e aceita sequências pessoais de fundos RGBA por `--background-dir`/`--background-fps`. Ao executar um jogo, a janela é redimensionada para 736x240 e apresenta os LCDs permanentemente lado a lado; ao voltar à biblioteca, retorna ao canvas de interface 400x480. A apresentação continua experimental e não representa compatibilidade de jogos. Backends Win32/Cocoa, áudio e controles de jogo ainda estão pendentes.
- **Android:** o crate Rust compila como `arm64-v8a` e expõe C ABI para carregamento 3DSX/NCSD/CIA claro, e uma entrada explícita para CIA criptografado com chaves fornecidas por chamada, além de abertura/biblioteca, fundos personalizados (com quadros separados para vertical e horizontal), preferência de orientação e geometria das duas telas, desenho/hit-test de controles virtuais e diagnóstico de CPU. As chaves CIA não são armazenadas no handle nem persistidas; assinaturas ticket/TMD ainda não são verificadas. Ainda não há Activity/host instalável que apresente essas superfícies, escolha mídias, solicite rotação do sistema ou encaminhe toques ao dispositivo HID do núcleo. Não considerar os controles jogáveis até essa última integração.
- **Contrato visual:** a lógica RGBA da biblioteca e as geometrias de tela/controles ficam em `aceris-core`; os frontends hospedam essas funções e preservam a identidade definida em `docs/IDENTIDADE_VISUAL.md`. Especificações e formatos de fundos estão em `docs/FRONTENDS.md`.
- **CI:** Rustfmt, Clippy e testes do workspace são executados para Linux, Windows e macOS; o build nativo Android ARM64 é validado em workflow separado.

Comandos locais de verificação:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --locked --workspace
```

O último comando deve ser executado e registrado separadamente; não está implícito nos três anteriores.


## Estado consolidado — 22/11/2026

> **Estado verificado em 22/11/2026 — HEAD 0dc68f9a2f0b17253cc491a1d3dd363fdffa1a3c.** CI aprovada em Linux, Windows, macOS e Android arm64-v8a. O homebrew Lua Player Plus Cookie Clicker em CIA NoCrypto carregou, executou código ARM11, leu RomFS e desenhou sua própria tela de erro. csndInit passou após HLE inicial de csnd:SND, mas Sound.init ainda falha. Nenhum jogo jogável foi validado.

- **CPU/memória:** ARM11 A32/Thumb, CP15, MMU/TLB, VFPv2, cache/write buffer e subconjunto SCU/SVCs implementados; segundo core, coerência multicore, I-cache/IMB e temporização ciclo-a-ciclo pendentes.
- **Loader:** CIA/NCSD/NCCH têm parsers e preparação; o primeiro CIA real chegou à tela de erro do próprio app. 3DSX é validado/relocado/preparado, mas ainda não integrado à sessão ARM11.
- **Kernel/IPC:** scheduler cooperativo, TLS, sincronização, subconjunto SVC e serviços HLE; IPC multi-processo, ciclo completo de processos/handles e serviços continuam incompletos.
- **GPU:** fila GX, DMA/MemoryFill, ProcessCommandList, DisplayTransfer, TextureCopy, FlushCacheRegions e pipeline PICA200 em evolução. Testes sintéticos não provam cena completa de jogo sem estado host-side.
- **Áudio:** DSP HLE e sinks ALSA, WinMM, CoreAudio e AAudio existem; nenhum áudio de jogo real foi ouvido/confirmado. csnd:SND inicial não resolve Sound.init.
- **Frontends:** X11, Win32, Cocoa e NativeActivity Android existem; CI não comprova execução visual/entrada/áudio em dispositivos.
