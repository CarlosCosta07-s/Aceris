# Inventário de funcionalidades do Azahar — revisão 30/11/2026

> Auditoria de superfície funcional baseada em documentação pública, README, Wiki, changelogs e comportamento de uso descrito publicamente. Não é uma engenharia reversa do projeto e não declara que todos os recursos listados estão disponíveis em todas as plataformas ou em todas as versões.

## 1. Regra de independência

O Azahar é referência de comportamento e cobertura de produto, não fonte de implementação. O Aceris continua:
- integralmente em Rust;
- desenvolvido somente na branch `main`;
- sem copiar, portar, traduzir ou reproduzir código, shaders, testes, fixtures, assets, fontes, dependências ou organização interna do Azahar;
- baseado em especificações públicas do hardware/formatos, testes próprios e conteúdo de jogo fornecido legalmente pelo usuário.

A GPL-3.0 do Azahar é uma razão adicional para manter a fronteira de independência. Esta auditoria não consultou nem utiliza código interno do emulador.

## 2. Versão de referência

Na data desta revisão, a referência estável mais recente é **Azahar 2127.1**, publicada em 29/11/2026. Ela substitui a 2127.0.1 como baseline de compatibilidade.

- **2127.1 (estável):** corrige regressões de reciclagem de superfícies OpenGL e trabalho redundante no Vulkan quando `Skip Duplicate Frames` está ativo; restaura a seleção de Anime4K no Vulkan; corrige DLC em ROM Bundles usados como cartucho; corrige persistência de configurações de depuração e vários problemas de ciclo de vida/entrada no Android, incluindo a retomada após background/foreground e o cálculo da área inicial de touch overlay.
- **2127.0.1 (estável anterior):** publicada em 24/11/2026; corrigiu reconhecimento de alguns formatos de arquivo no desktop e o pacote universal macOS ARM64.
- **2127.1-rc1 (27/11/2026):** release candidate anterior à 2127.1 estável. Seus itens relevantes foram incorporados à versão estável; não deve mais ser tratada como versão mais recente.
- **2127.0 (23/11/2026):** introduziu ou consolidou configurações por aplicativo no Android, ADPF, FastInterp para ambientes sem JIT, ROM Bundles, 3GX v3 e melhorias de latência, áudio, GPU e GSP.

Para o Aceris, a 2127.1 é a referência de comportamento atual. Os recursos introduzidos na 2127.0 continuam relevantes, mas são requisitos independentes: não significam que o Aceris precise priorizar ROM Bundles, plugins ou multiplayer antes de conseguir iniciar e jogar um título comercial.

## 3. Inventário de superfície funcional

### 3.1 Biblioteca, identidade e conteúdo

| Recurso observado/documentado no Azahar | O que resolve para o usuário | Estado/decisão no Aceris |
|---|---|---|
| Biblioteca de jogos adicionados pelo usuário | Descoberta e abertura sem navegar pelo filesystem a cada sessão | **Já existe parcialmente:** Home, Jogos, Favoritos, Recentes, Homebrew, varredura multi-pasta, busca e filtros. A experiência de importação e a apresentação de metadados ainda podem evoluir. |
| Detalhes e configurações por jogo | Identidade e ajustes sem afetar outros títulos | **Parcial:** Aceris tem overrides por Title ID para layout/telas e controles; ainda falta um painel completo de propriedades com categorias de configuração por título. |
| Instalação/gestão de CIA, updates e DLC | Ciclo de vida do conteúdo instalado | **Parcial:** o loader consegue abrir CIA com conteúdo externo AES-CBC usando ticket/common key material fornecido pelo usuário, e NCCH com chaves AES normais já derivadas. Ainda não há instalação persistente, gestão de títulos/updates/DLC nem integração automática de KeyX por keyslot/SEEDDB. |
| ROM Bundles `.bcxi`, `.bcci`, `.bcia` | Agrupar jogo base e conteúdos adicionais, como updates, DLC e dados de sistema, em um arquivo | **Não disponível:** investigar a especificação pública e desenhar um leitor independente só depois do fluxo de jogo base estar estável. |
| Compressão e descompressão de conteúdo | Reduzir armazenamento e facilitar distribuição local de conteúdo do próprio usuário | **Não disponível:** não priorizar antes de loader, armazenamento e gestão de conteúdo. |
| Atalhos para abrir títulos diretamente | Retomar um jogo sem percorrer a biblioteca | **Não disponível:** candidato posterior para Android/desktop, sempre com ciclo de vida e parâmetros seguros. |
| Ignorar arquivos/pastas ocultos | Evitar varrer dados internos e entradas indesejadas | **Aplicável agora:** Aceris deve manter a varredura restrita aos tipos permitidos e pular dotfiles/dotfolders sem esconder conteúdo legítimo escolhido pelo usuário. |

### 3.2 Execução e desempenho

| Recurso/abordagem observada | Resultado pretendido | Estado/decisão no Aceris |
|---|---|---|
| Intérprete rápido para ambientes sem JIT (FastInterp, usado pelo Azahar em iOS/tvOS) | Melhorar execução quando recompilação dinâmica não é usada | **Estudo de técnica, não paridade direta:** não portar o intérprete. Medir o interpretador ARM11 próprio, otimizar despacho/decodificação e validar cada alteração com testes de equivalência. |
| ADPF no Android | Informar ao sistema operacional quando há rajadas de trabalho de CPU e melhorar a política de desempenho | **Não disponível:** candidato de alta prioridade depois de medir baseline em aparelhos. A melhora de 15% em um aparelho Mali é um resultado reportado pelo Azahar, não uma promessa para o Aceris. |
| Turbo de alternância e turbo enquanto a tecla está pressionada | Acelerar trechos e voltar ao ritmo normal imediatamente | **Parcial/não exposto como recurso completo:** o Aceris tem controle de execução em desenvolvimento, mas precisa medir tempo guest, pacing e áudio antes de oferecer uma função de velocidade confiável. |
| Limite de frames enviados à GPU / skip de quadros duplicados | Equilibrar latência de entrada e custo de renderização | **Não disponível como configuração:** avaliar após o pipeline PICA200 estiver correto e existirem métricas separadas de guest, render e apresentação. |
| Menor latência de áudio, frame e entrada | Tornar controles e áudio mais responsivos | **P0/P1:** aplicar a mesma disciplina de medição em cada fronteira do Aceris; não alterar temporização guest sem teste determinístico. |
| Cache de shaders e recuperação após crash | Reduzir compilações repetidas e recuperar de cache corrompido | **Parcial:** o Aceris possui cache de pipeline host em evolução; ainda precisa versionamento, invalidação, diagnóstico e testes de recuperação. |

### 3.3 Gráficos e vídeo

| Recurso/abordagem observada | Estado/decisão no Aceris |
|---|---|
| Renderizadores OpenGL/Vulkan e fallback de software, conforme plataforma | Aceris usa `wgpu` para apresentar LCDs já compostos. Isso **não** equivale a rasterizar PICA200 na GPU host. Completar PICA200 e validar o caminho CPU-oráculo é P0. |
| Resolução interna superior à resolução nativa do 3DS | Não disponível no Aceris; depende do renderizador PICA200, não de apenas ampliar o framebuffer final. |
| Filtros de textura, inclusive Anime4K em determinados backends | Não disponível no Aceris; não criar opções sem efeito real. |
| Texturas personalizadas | Não disponível; requer origem de arquivos local, identidade robusta por título, cache privado e invalidação. |
| MSAA experimental | Não disponível; só considerar depois de correção e testes de rasterização, resolve e memória. |
| Aviso e recuperação do cache Vulkan após crash | Candidato de confiabilidade; precisa ser específico ao backend e preservar o cache válido quando possível. |
| Captura de screenshot e gravação/dump de vídeo | Screenshot básico existe no Aceris. Gravação/dump de vídeo ainda não está disponível e depende de uma cadeia de captura/encoder validada por plataforma. |
| Visualização/diagnóstico PICA | Aceris precisa de ferramentas próprias para command lists, superfícies, scanout e estágios de composição; não copiar ferramentas ou UI de terceiros. |

### 3.4 Controles e experiência durante a partida

| Recurso observado/documentado | Estado/decisão no Aceris |
|---|---|
| Mapeamento de teclado e controles físicos | **Parcial:** hosts já recebem parte dos eventos e o Android dispõe de editor de mapeamento; fechar seleção de dispositivo, eixos, hotkeys e validação física/desktop. |
| Auto-map de controle | Não disponível como fluxo completo e confiável em todas as plataformas. Candidato após a camada comum de dispositivos. |
| Resolução de bindings conflitantes | Candidato próximo: ao atribuir um controle já ocupado, oferecer substituir, limpar o antigo ou cancelar. Persistir de forma atômica. |
| Hotkey Enable, combinação de atalhos, turbo hold | Não disponível como sistema unificado; primeiro definir ações comuns e conflitos, depois ligar os atalhos por host. |
| Controle virtual e layout touch | **Parcial e em evolução:** Aceris já tem editor Android de visibilidade, opacidade, tamanho, posição e perfis; validar em aparelho, safe area, resize, pause/resume e gamepad conectado. |
| Teclado virtual durante a emulação | O Android já possui teclado de entrada na biblioteca; falta decidir e implementar um teclado guest contextual para campos do jogo. |
| Emulação de movimento pelo mouse/sensores | Não disponível como recurso completo. Exige calibragem, filtros, mapeamento de eixos e validação com jogos que realmente leem esses sensores. |
| Layout das duas telas | **Parcial:** Aceris possui seis modos básicos e troca de telas; faltam layout personalizado completo, separação em janelas desktop e validação ampla de proporções/inputs. |

### 3.5 Sistema, áudio, plugins e ferramentas avançadas

| Recurso observado/documentado | Estado/decisão no Aceris |
|---|---|
| Save states, quick save/load e slots | **Infraestrutura parcial, recurso de usuário indisponível:** só expor quando o snapshot cobrir CPU, RAM, MMU/cache, GPU/GSP, DSP/CSND, kernel, serviços, timers, arquivos e identidade/versão. |
| Compatibilidade de save state por versão | Obrigatório para o Aceris quando os snapshots estiverem completos: rejeitar incompatibilidade de formato/versão com mensagem clara e preservar backups anteriores. |
| Multiplayer sem fio/local por salas | Azahar 2126 documenta criação/entrada em salas e lobby público no Android, com limites de conectividade descritos pelo projeto. **Não disponível no Aceris:** exige implementação UDS/rede e testes de protocolo; não é prioridade antes de um jogo solo jogável. |
| Cheats por jogo | Recurso conhecido no ecossistema de uso do Azahar; a documentação pública de usuário descreve códigos vinculados ao Title ID. **Não disponível no Aceris:** só após identidade, validação de formato e controles de segurança. Fonte de uso secundária; confirmar em build oficial antes de tratar detalhes como contrato. |
| Plugins 3GX v3 | Suportado pelo Azahar 2127.0. **Não disponível no Aceris:** só considerar após loader, sandbox/contratos e serviços ARM11 necessários. |
| Free camera e RPC | O changelog 2127.0 documenta free camera controlada via RPC e métodos RPC de save state/input. **Não disponível no Aceris:** candidata para ferramenta de depuração, separada do caminho normal de jogo e com porta local/autenticação seguras. |
| Estado de bateria do 3DS | Azahar permite definir valor/carregamento ou seguir bateria do host. **Parcial no Aceris:** consultas PTM básicas existem; configuração fiel do estado e LED ainda não. |
| Efeitos de áudio/echo e CSND | Azahar documenta delay/echo HLE e CSND. **Parcial no Aceris:** DSP/CSND existem em desenvolvimento, mas áudio audível e compatibilidade ainda precisam de teste. |
| Filmes determinísticos/record-replay de entrada | Não disponível como recurso para jogador no Aceris; exige sincronização guest determinística, estado de input e versão de software. |
| Ferramentas de depuração | Aceris tem logs e overlay básico de diagnóstico. Step/frame advance, inspeção de memória/CPU/GPU e traces exportáveis ainda não são um conjunto funcional completo. |
| NFC/Amiibo, câmera, microfone e serviços de sistema avançados | Não tratar como já confirmados por esta auditoria de changelog. Manter em lista de investigação e só expor com evidência de suporte upstream, requisitos e teste independente. |

#### Auditoria específica do loader criptográfico — 30/11/2026

O caminho comercial tem três camadas criptográficas diferentes, que não devem ser confundidas:

- **CIA externo:** o parser lê ticket/TMD e verifica o hash SHA-256 do conteúdo; a rota de CIA criptografado pode descriptografar a title key com `TicketCommonKeyStore` e então AES-CBC do conteúdo. Esse store exige KeyX/KeyY ou uma normal key já fornecidos pelo usuário. Assinaturas RSA do ticket/TMD ainda não são verificadas.
- **NCCH interno:** o parser já seleciona o keyslot pelo byte de flags 3 e constrói AES-CTR para extended header, ExeFS e RomFS. A API nova lê os primeiros 16 bytes da assinatura NCCH como KeyY primária, deriva as normal keys de menu-info e conteúdo a partir de KeyX fornecido pelo chamador e, quando o método seleciona slot `0x2C`, o mesmo KeyX deve ser usado nos dois grupos. O carregador de sistema ainda recebe as normal keys prontas; a derivação ainda não está ligada automaticamente aos caminhos `.3ds`/`.cci`/`.cia`.
- **Seed Crypto (flag 0x20 em `ncchflag[7]`):** o cabeçalho traz o verificador em `0x114`. O Aceris agora calcula SHA-256 da seed de 16 bytes seguida do Program ID little-endian para validar esse word e deriva a KeyY secundária como os 16 primeiros bytes de SHA-256 da KeyY primária concatenada à seed. Há vetores de teste próprios. Ainda falta parser da SEEDDB fornecida pelo usuário, consulta por Title ID e integração no loader.
- **Slots e modos especiais:** `content_keyslot()` identifica `0x2C`, `0x25`, `0x18` e `0x1B`; ainda falta um store NCCH configurável por slot para KeyX fornecidas pelo usuário. `FixedCryptoKey` (bit 0 da flags byte 7) é recusado explicitamente, sem incorporar chaves de debug. New 3DS/Old 3DS também precisa de validação por slot/firmware e por título.
- **Assinaturas:** o parser estrutural usa os 16 primeiros bytes do campo de assinatura como material KeyY, mas não verifica a assinatura RSA do NCCH. A verificação de hashes de ExeFS/extended header cobre integridade de regiões, não autenticação do cabeçalho.

Conclusão operacional: a primitiva Seed Crypto já existe, mas **nenhum jogo comercial fica automaticamente desbloqueado por isso** até haver configuração segura de KeyX por slot e SEEDDB, integração com NCSD/CIA e validação com um título criptografado fornecido pelo mantenedor. Não colocar keys, seeds, tickets, certificados ou conteúdo no repositório/CI.

Referências públicas: [NCCH — 3dbrew](https://www.3dbrew.org/wiki/NCCH), [AES Registers — 3dbrew](https://www.3dbrew.org/wiki/AES_Registers), [SEEDDB — 3dbrew](https://www.3dbrew.org/wiki/Anti_Savegame_Restore) e [Filesystem services — 3dbrew](https://www.3dbrew.org/wiki/Filesystem_services).
#### Auditoria específica de áudio — 30/11/2026

A lista pública de comandos do 3DS permite transformar “áudio parcial” em lacunas verificáveis:

- **CSND `csnd:SND`:** o dispatcher atual atende Initialize, Shutdown, ExecuteCommands, Acquire/ReleaseSoundChannels, Acquire/ReleaseCaptureUnit, Flush/Store/InvalidateDataCache e Reset. O protocolo público também define **PlaySoundDirectly (`0x00040080`)**, que seleciona um dos quatro canais de reprodução direta e sua prioridade, usando metadados registrados na região Offset3 da shared memory. O código atual armazena `direct_sound_offset`, mas não despacha esse comando nem interpreta essa região. A estrutura de Offset3 ainda precisa de especificação independente ou trace reproduzível; não inventar layout.
- **DSP `dsp::DSP`:** o dispatcher cobre RecvData/RecvDataIsReady, SendData/SendDataIsEmpty, SetSemaphore, ConvertProcessAddressFromDspDram, WriteProcessPipe, ReadPipe, GetPipeReadableSize, ReadPipeIfPossible, LoadComponent, UnloadComponent, Flush/InvalidateDataCache, RegisterInterruptEvents, GetSemaphoreEventHandle, SetSemaphoreMask e GetHeadphoneStatus. A tabela pública também lista SendFifoEx/RecvFifoEx, Get/Clear/MaskSemaphore, CheckSemaphoreRequest, GetPhysicalAddress/GetVirtualAddress, wrappers de filtros IIR/EQ, leitura/escrita SPI2 e ForceHeadphoneOut/GetIsDspOccupied. São lacunas de cobertura; a ordem de implementação deve seguir os serviços realmente pedidos pelo título.
- **`LoadComponent` (`0x001100C2`):** o request contém tamanho, masks de memória de programa/dados e buffer traduzido. A documentação pública descreve um blob DSP assinado por RSA: cabeçalho `DSP1`, tamanho, máscara de regiões de memória, 1–10 segmentos e SHA-256 por segmento. O handler atual apenas define `component_loaded = true`, sinaliza o semáforo e devolve os descritores; não lê, valida nem carrega o blob na DSP RAM. Isso é um sucesso sintético, não carregamento de firmware. Não classificar o DSP como inicializado até a semântica HLE/firmware ficar explícita e testada.
- **Motor DSP/CSND:** o modelo de DSP produz mistura de vozes PCM8/PCM16/ADPCM mono; CSND tem 32 canais PCM8/PCM16/IMA-ADPCM. PSG/noise ficam silenciosos e capture units são somente bookkeeping; filtros, captura, efeitos e sincronização de hardware ainda não estão completos.
- **Evidência do homebrew:** o registro do Cookie Clicker diz que `csndInit()` passou depois do HLE inicial, mas `Sound.init` falhou mais adiante. A investigação estática encontrou uma rota `dsp::DSP`; não existe ainda trace runtime pós-correção que determine qual comando ou resposta causa a falha. Portanto não atribuir a falha a um comando específico sem repetir o ensaio local.

Referências independentes: [3dbrew — CSND Services](https://www.3dbrew.org/wiki/CSND_Services), [CSND:PlaySoundDirectly](https://docs.mikage.app/CSNDPlaySoundDirectly/), [CSND Shared Memory](https://www.3dbrew.org/wiki/CSND_Shared_Memory), [DSP Services](https://www.3dbrew.org/wiki/DSP_Services), [DSP:LoadComponent](https://docs.mikage.app/DSPLoadComponent/) e [DSP Binary](https://docs.mikage.app/DSP_Binary/). Esses protocolos documentam o hardware/serviços, não uma especificação completa do comportamento de todos os jogos.
### 3.6 Robustez específica por plataforma

O Azahar 2127.1 estável confirma que esses pontos são regressões reais de produto, não apenas itens de uma RC:
- reciclagem de superfícies e buffers OpenGL;
- custo de skip de quadros duplicados no Vulkan;
- disponibilidade de filtros por backend;
- recuperação da sessão Android depois de background/foreground;
- medição da área útil e safe-area dos controles touch;
- persistência de configurações e defaults;
- integridade de DLC dentro de ROM Bundles.

Aceris deve transformar cada tema aplicável em teste próprio, sem replicar patches: lifecycle Android, recriação de surface, driver/backend selecionado, primeira imagem, tempo de apresentação, gamepad conectado durante o boot, caminhos Unicode e consistência do conteúdo adicional.

## 4. Home do Aceris — referência visual separada do Azahar

A Home de produto é guiada pelo protótipo de console enviado pelo mantenedor, não pela aparência do Azahar. O código atual em `crates/aceris-core/src/video/library.rs` já tem o esqueleto da composição:
- rail fixo à esquerda com marca Aceris e cinco destinos originais;
- título selecionado e metadados no topo;
- prateleira horizontal de cinco posições para capas verticais, com a última parcialmente cortada pela viewport;
- seleção com realce vermelho da paleta Aceris;
- comandos contextuais inferiores para jogar/continuar, favorito, opções e alternar apresentação da coleção.

O protótipo é referência de composição, proporção e hierarquia, não um asset final. Não usar logo, símbolo, fonte, ícone ou arte de jogo da Nintendo ou de outro emulador. A Home precisa usar recursos e dados reais do Aceris, estado vazio de importação, seleção visível e navegação coerente com toque, gamepad, teclado e mouse. Android permanece em paisagem.

## 5. Ordem realista para adotar a cobertura

### P0 — fazer um jogo comercial compatível chegar a uma sessão jogável
1. **Loader e identidade do título:** NCSD/NCCH/ExeFS/RomFS/CIA com validação consistente de limites, hashes, Title ID e regiões; completar o caminho de conteúdo criptografado com material de chave fornecido pelo próprio usuário. Separar reconhecer, carregar, instalar e aplicar update/DLC — são etapas distintas.
2. **Kernel ARM11 e sincronização:** fechar os SVCs exigidos pelo título, temporização, estados de thread, IRQ/timers e ciclo de vida de objetos. Resolver as lacunas estruturais de processos independentes, namespaces de handles e IPC request/reply/receive antes de expandir serviços dependentes disso.
3. **Serviços HLE guiados por execução real:** completar somente os comandos necessários de `srv`, `fs`, `apt`, `cfg`, `am`, `hid`, `gsp`, `dsp` e `csnd`, usando ACL do exheader e traces guest para distinguir serviço ausente, negado, não inicializado e comando inválido. Não transformar stubs em sucesso fictício.
4. **GPU PICA200/GSP:** provar a cadeia guest command → DMA/memória → vertex fetch/shader → clipping/rasterização/fragmentos → color/depth target → DisplayTransfer/scanout, com sincronização e interrupções corretas. O presenter `wgpu` atual não substitui esse pipeline.
5. **HID ponta a ponta:** confirmar que botões, circle pad e touchscreen chegam à memória/serviço lidos pelo guest, com press/release, coordenadas e polling corretos.
6. **Áudio audível:** completar e validar os caminhos `csnd:SND` e `dsp::DSP`, buffers, formatos, interrupções, mixagem, sincronização e saída host. A existência dos módulos não comprova áudio funcional em jogo.
7. **Filesystem e progresso:** garantir RomFS, save data, extdata e SDMC com semântica suficiente para o título, persistência após reiniciar e erros corretos; completar instalação/updates/DLC quando os títulos escolhidos exigirem.
8. **Desempenho e estabilidade:** medir sessão completa com MMU e serviços ativos em Release, no mesmo jogo/entrada/orçamento; depois medir PC x86-64 e Android ARM64 físicos. Benchmark sintético de CPU não é FPS de jogo.

### P1 — recursos de qualidade de uso
1. Configuração por jogo com herança global e overrides versionados por Title ID.
2. ADPF Android ou API de desempenho suportada, com fallback e telemetria apenas local.
3. Mapeamento completo de controle, auto-map, conflito de bindings e hotkeys.
4. Gerenciador real de conteúdo: CIA, updates e DLC; depois avaliar ROM Bundles.
5. Save states completos, com identidade e compatibilidade de versão.
6. Layout de telas personalizável, resolução interna e filtros somente quando o pipeline GPU permitir.
7. Cheats por título e mod/texture pipeline, apenas com contratos de arquivo e testes próprios.

### P2 — ferramentas e ecossistema avançado
1. Multiplayer UDS e salas.
2. Plugins 3GX e ferramentas de desenvolvimento.
3. RPC local, controle externo, free camera, frame advance e traces.
4. Movie record/replay e captura de vídeo.
5. Amiibo/NFC, câmera, microfone e sensores avançados se forem tecnicamente viáveis e necessários.
6. Backup/exportação de configurações e perfis por dispositivo.

A ordem é deliberada: não vamos implementar dezenas de opções decorativas ou parcialmente ligadas enquanto o loader, a CPU, a GPU, o áudio e os serviços ainda impedirem jogos comerciais de jogar.

## 6. Referências públicas

- README oficial e requisitos: https://github.com/azahar-emu/azahar
- Releases e changelogs oficiais: https://github.com/azahar-emu/azahar/releases
- Azahar 2127.0 (anúncio e changelog): https://github.com/azahar-emu/azahar/discussions/2853
- Azahar 2127.0.1: https://github.com/azahar-emu/azahar/discussions/2871
- Azahar 2127.1 estável: página oficial de releases, publicada em 29/11/2026: https://github.com/azahar-emu/azahar/releases
- Azahar 2126.0 (salas multiplayer Android): https://github.com/azahar-emu/azahar/discussions/2390
- Wiki oficial (armazenamento Android, builds, dumping e compatibilidade): https://github.com/azahar-emu/azahar/wiki
- Guia independente de uso (cheats, layouts e instalação; detalhes devem ser confirmados na versão oficial antes de virar especificação): https://www.owl3d.com/guides/azahar-emulator-setup

**Conclusão:** “paridade” deve significar equivalência de resultado para os recursos realmente implementados e testados, não reprodução da implementação nem promessa de que todo jogo comercial funcionará. O Aceris deve avançar por título e subsistema, com código, interfaces, testes, UI e decisões de engenharia próprios.
