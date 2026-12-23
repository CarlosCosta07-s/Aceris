# Matriz de capacidades reais do Aceris

> Auditoria de produto e código — revisão 20/12/2026. Complementa o [plano de implementação](PRODUCT_IMPLEMENTATION_PLAN.md) e a [especificação de experiência](USER_EXPERIENCE.md). Retrata o código observado nesta revisão e deve ser atualizada junto às funcionalidades.

**Regra de leitura:** suporte no core, capacidade na ABI e opção disponível na interface são três níveis diferentes. Um tipo, registrador, parser, sink de áudio, helper ou função exportada não significa por si só que o usuário tenha uma opção funcional.

## 1. Legenda

- **Disponível:** fluxo ligado à aplicação e com comportamento observável no escopo indicado.
- **Parcial:** existe parte do fluxo, mas há restrições, ausência de integração completa ou validação pendente.
- **Não disponível:** não há ação funcional exposta ao usuário.
- **Não validado em hardware:** pode compilar ou ter teste automatizado, mas falta confirmação em dispositivo ou driver físico.

## 2. Biblioteca e navegação

| Capacidade | Estado | Comportamento observado e limite |
|---|---|---|
| Página inicial | Disponível — protótipo funcional | Home em console shell com rail Aceris, título selecionado e metadados, carrossel de cinco posições (a quinta pode ficar parcialmente cortada), estados Recente/Favorito e faixa inferior de ações contextuais. Composição baseada no protótipo fornecido pelo mantenedor; paleta e símbolos são originais do Aceris. |
| Jogos, Favoritos, Recentes e Homebrew | Disponível | Seções próprias na biblioteca compartilhada em Rust. |
| Pesquisa | Disponível | Pesquisa local pelo título derivado do nome e pelo caminho; não consulta Title ID nem catálogo externo. |
| Favoritos | Disponível | Persistidos em .aceris/favorites.txt, identificados por caminho completo com prefixo versionado. |
| Recentes | Disponível | Persistidos em .aceris/recent.txt; mantém até 24 identificadores e a ordem de execução. |
| Grade e lista | Parcial | Alternância presente na biblioteca horizontal; retrato usa fallback responsivo. Grade/Lista e ordenação A–Z/Z–A são persistidas em `.aceris/library_preferences_v1.txt`. |
| Ordenação A–Z/Z–A | Disponível | Alterna a ordem alfabética da coleção atual. Recentes preserva a ordem de execução. Não há ordenação por tamanho, data de adição ou tempo de jogo. |
| Filtro por extensão | Disponível | Filtra Todos, .3DS, .CCI, .CIA e .3DSX sem diferenciar caixa. É uma classificação pelo nome do arquivo, não valida conteúdo, instalação ou compatibilidade. |
| Atualização manual | Disponível | Reexecuta a varredura da biblioteca em memória. |
| Várias pastas | Parcial | Modelo persistente de várias raízes e opção de recursão; a configuração atual usa caminhos de filesystem. |
| Recursão | Disponível | Pode ser ativada/desativada; limitada em profundidade e sem seguir links simbólicos durante a travessia. |
| Adicionar pasta | Parcial | Usuário digita um caminho existente. Ainda não há seletor nativo de diretório no desktop nem SAF Android. |
| Remover pasta | Parcial | Remove raiz configurada e revarre; a última raiz não pode ser removida. A interface lista até três caminhos diretamente e informa quantos adicionais existem. |
| Progresso/cancelamento da varredura | Não disponível | A varredura é síncrona no fluxo atual; não há progresso detalhado nem cancelamento pelo usuário. |
| Varredura incremental/monitoramento automático | Não disponível | Há varredura ao iniciar e atualização manual; não há watcher de filesystem nem cache incremental de índice. |
| Duplicatas | Parcial | O scanner deduplica caminhos e raízes sobrepostas. Não identifica cópias byte-a-byte do mesmo jogo em caminhos diferentes. |
| Seleção múltipla/ações em lote | Não disponível | Não há seleção múltipla da biblioteca. |
| Capas e metadados de jogos | Parcial | Home e cards usam ícones SMDH quando disponíveis e arte geométrica de fallback; título e extensão são exibidos, com marcadores Recente/Favorito. Ainda não há catálogo externo de capas, editor de metadados completos, editor/cadastro de Title ID, tempo de jogo ou publisher/ano validados. |
| Página detalhada do jogo | Não disponível | Não há painel de propriedades do título. |

**Evidência principal:** crates/aceris-core/src/video/library.rs — LibraryPage, LibraryFormatFilter, LibraryScanConfig, scan_games_from_directories, Library::from_scan_settings, toggle_view_mode, toggle_sort_order, filtered_entries, render_landscape e click_responsive.

## 3. Formatos, carregamento e identidade dos jogos

| Capacidade | Estado | Comportamento observado e limite |
|---|---|---|
| Scanner .3DS/.CCI | Parcial | Extensões são listadas. O carregamento NCSD comum depende das condições NoCrypto suportadas pelo loader; a extensão sozinha não valida o arquivo. |
| Carregar .3DSX | Parcial | Caminho de homebrew existe no loader. A presença no catálogo não garante que toda aplicação homebrew funcione. |
| Carregar .CIA | Parcial | O lançamento direto usa o conteúdo de boot selecionado pelo TMD e pode resolver criptografia externa AES-CBC e interna NCCH AES-CTR com material do usuário. Ainda não instala títulos de forma persistente nem gerencia updates/DLC. |
| Conteúdo criptografado | Parcial — integração de lançamento recém-concluída, sem validação comercial | Desktop e Android leem `.aceris/sysdata/aes_keys.txt` e `seeddb.bin` opcionais e passam os stores ao loader NCSD/CIA. A API cobre KeyX por slot, ticket common keys e Seed Crypto. Ainda faltam testes com NCSD/CIA comerciais criptografados fornecidos pelo mantenedor, verificação RSA de assinaturas e validação de todos os slots/modos New 3DS. Aceris não descobre, baixa, gera nem distribui chaves. |
| RomFS de CIA criptografado | Parcial — fixture sintética | O loader agora reabre a fonte CIA de forma independente, remove AES-CBC e NCCH AES-CTR conforme as flags, valida superbloco/IVFC e publica Level 3 sob demanda em `fs:USER`. Não há ainda validação com jogo comercial, e os demais arquivos/arquivos instalados, save data e extdata continuam com cobertura parcial. |
| Carregamento por origem reabrível | Parcial — integração local concluída | `GameImageSource` e `PathImageSource` permitem identificar e carregar NCSD/CCI, CIA e 3DSX por leitores independentes. Desktop e Android já usam o contrato através do adaptador local; a configuração criptográfica continua ativa e a identidade de save state pode ser calculada por outro leitor. A biblioteca ainda persiste caminhos e o Android ainda não tem provedor SAF, `SourceId` ou `SourceDescriptor`. |
| Identidade de título por Title ID | Parcial | System::game_identity expõe o program ID de NCCH em NCSD/CCI e o Title ID do TMD em CIA após conferir o NCCH. 3DSX permanece sem identidade; região, produto, versão/revisão e metadados na biblioteca ainda faltam. SourceId da biblioteca continua baseado no caminho. |
| Relatório de compatibilidade por título | Não disponível | Há mensagens de erro e diagnóstico de execução, mas não há classificação de compatibilidade ou histórico por jogo. |

**Evidência principal:** crates/aceris-core/src/video/library.rs, crates/aceris-core/src/loader.rs, frontends/android/src/lib.rs, frontends/desktop/src/main.rs e docs/FRONTENDS.md.

## 4. Jogo, telas e entrada

| Capacidade | Estado | Comportamento observado e limite |
|---|---|---|
| Apresentar as duas telas | Disponível | Composição das telas LCD existentes para a superfície do host, mantendo proporção. |
| Modos de tela básicos | Parcial | Menu oferece lado a lado, vertical, superior ampliada, inferior ampliada e somente superior/inferior; Android segue rotação e desktop redimensiona a janela. Perfil global persistido separadamente para retrato/paisagem; override por jogo e teste físico pendentes. |
| Trocar tela principal/secundária | Parcial | A ação Trocar telas troca a posição dos LCDs sem perder a identidade física; o toque continua ligado ao LCD inferior. Falta validação em aparelho e nos backends desktop. |
| Layout personalizado/ajuste fino/janela separada | Não disponível | Não há editor de posição, tamanho ou espaçamento, nem janela independente por tela. |
| Touchscreen da tela inferior | Parcial | O mapeamento usa o retângulo atual do LCD inferior nos seis modos e após a troca; ainda falta validar toque físico em aparelho e gestos complexos. |
| Botões digitais | Parcial | O core define bits para D-pad, A/B/X/Y, L/R, Start/Select e bits internos para ZL/ZR; hosts atualmente encaminham D-pad, A/B/X/Y, L/R e Start/Select. ZL/ZR de New 3DS ainda exigem `ir:rst` e não são anunciados ao guest. |
| Circle Pad analógico | Parcial | Desktop (GilRs) e Android (NativeActivity) encaminham o eixo primário X/Y ao Circle Pad (±156); o eixo Y é invertido conforme o host. A deadzone global configurável é 8%, 12%, 16%, 20% ou 24% (padrão 16%), persistida em `.aceris/gamepad_settings_v1.txt`. Faltam perfis por dispositivo/jogo, curvas de sensibilidade, inversão configurável e validação com controles físicos. |
| Perfis de controle/remapeamento | Parcial | Controles virtuais Android têm layout global e override por Title ID; o remapeamento de teclado/gamepad físico e perfis por dispositivo ainda não estão disponíveis. |
| Deadzone/sensibilidade/inversão | Parcial | Zona morta configurável globalmente em cinco níveis (8/12/16/20/24%), persistida em arquivo versionado e aplicada no próximo movimento do eixo. Curva de sensibilidade e inversão de eixos configurável ainda não existem. A escala/posição dos controles virtuais é independente. |
| Controles virtuais Android | Parcial | Editor funcional para visibilidade, opacidade em níveis, escala, presets, posições por arraste, tamanho por pinça, layouts por orientação e herança/overrides por Title ID. Falta validação em aparelho físico e melhor integração com controles físicos. |
| Multi-touch | Parcial | NativeActivity coleta ponteiros e o app mantém estado multitoque; falta validar em aparelho e todas as combinações de stylus + botões. |
| Gamepad físico desktop | Parcial | Backend GilRs para Windows/Linux/macOS: lê o primeiro controle conectado, acompanha conexão/desconexão e mapeia D-pad, A/B/X/Y, L/R, Start/Select e analógico esquerdo; teclado continua combinado. Sem seletor de dispositivo, remapeamento, perfis por dispositivo ou validação com hardware físico. |
| Gamepad físico Android | Parcial | NativeActivity recebe eixos X/Y de eventos joystick USB/Bluetooth e eventos de tecla para D-pad, A/B/X/Y, L1/R1 e Start/Select. Usa deadzone global configurável (8/12/16/20/24%, padrão 16%). L2/R2 aguardam `ir:rst` do New 3DS. Sem remapeamento, seleção de dispositivo, eixos adicionais ou validação física. |
| Menu rápido/pausa | Parcial | Android tem botão MENU e Voltar; PC usa Esc. Continuar, Reiniciar e Voltar têm confirmação preventiva; as filas host de áudio são limpas ao pausar. O menu oferece Capturar tela e Diagnóstico, além de layouts e ajustes de controles disponíveis por plataforma. Atalho configurável, ajuste fino e validação física pendentes. |
| Atalhos configuráveis | Não disponível | Existem teclas/eventos específicos do host, mas não há editor de atalhos. |
| Screenshot durante a partida | Parcial | Ação Capturar tela no menu rápido salva a composição atual em PNG e mostra confirmação no painel. Android grava em `.aceris/screenshots` dentro dos dados do app; desktop grava em `screenshots` na pasta de configurações e imprime o caminho. Escolha de destino por diálogo e validação física ainda pendentes. |

**Evidência principal:** crates/aceris-core/src/input.rs (InputState, InputSnapshot, pad e touch_from_surface_point), crates/aceris-core/src/video/frontend.rs, frontends/android/src/app.rs (apply_game_input, hit_virtual_button e step_game_into) e frontends/android/src/native_activity.rs.

## 5. Configurações, preferências e dados de usuário

| Capacidade | Estado | Comportamento observado e limite |
|---|---|---|
| Modo Desempenho/Fast Memory | Disponível, avançado | Opt-in persistido em .aceris/performance_mode.txt e aplicado antes do próximo jogo. Desvia do modelo preciso de D-cache e pode causar incompatibilidade; não é ganho garantido. |
| Log de desempenho desktop | Parcial | Opt-in por ACERIS_PERFORMANCE_LOG=1 ou arquivo .aceris/desktop_performance_log_v1.txt; imprime relatórios locais de tempo host. |
| Overlay de diagnóstico em jogo | Parcial | A ação Diagnóstico do menu rápido ativa um painel em desktop e Android com PC ARM11, quantidade/primeira requisição IPC não tratada e resumo opcional de tempos/FPS apresentados pelo host. Quando a sessão PICA de software está ativa, também mostra hits/misses/taxa de acerto, tiles residentes/decodificados, evictions, invalidações e bytes-fonte lidos pela cache. Esses contadores são da cache de CPU, não tráfego total de GPU nem velocidade guest. Ainda faltam métricas de execução guest e validação física. |
| Métricas de desempenho Android | Parcial | Monitor registra tentativas, apresentação, percentis e uso do presenter; relatórios são diagnósticos locais, não overlay configurável de usuário. |
| Fast Forward/velocidade alternativa | Não disponível | Não há controle de velocidade de emulação na interface; não confundir FPS host com velocidade guest. |
| FPS/frametime em overlay | Disponível — métrica host | A opção persistente Mostrar FPS exibe FPS realmente apresentado e intervalo médio entre apresentações, atualizado em janelas de 500 ms nos frontends desktop e Android. Intervalos maiores que dois segundos (por exemplo, app em segundo plano) são excluídos da média. Não representa velocidade guest. |
| Mídia externa | Parcial | O host Android pode detectar mídia externa e informar estado à biblioteca; não é oferecido por todas as plataformas e não identifica o conteúdo tocado. |
| Configurações do launcher | Parcial — interface real disponível | A página de Configurações possui as categorias Biblioteca, Desempenho, Controles e Personalização. Inclui pastas múltiplas, recursão, atualização, Grade/Lista, A–Z/Z–A, Fast Memory, zona morta, opções de controles virtuais e preferências visuais. Ainda não há uma central completa de Sistema, Gráficos, Áudio, Diagnóstico ou perfis gerais por jogo. |
| Configurações por jogo | Parcial | Overrides de layout por Title ID, com herança global, orientação independente e restauração por título. Categorias gerais de configurações por jogo ainda não existem; 3DSX sem identidade herda o perfil global. |
| Backup/exportação de configurações | Não disponível | Não há fluxo de exportação/importação. |
| Save data/extdata do jogo | Parcial | Diretórios de armazenamento por jogo existem nos caminhos HLE atuais. Isso não equivale a suporte completo a todos os serviços de armazenamento do console. |
| Save states | Infraestrutura parcial; recurso de jogo indisponível | Core possui envelope e tabela de seções versionados, checksum, identidade por hash exato do jogo e armazenamento de slots por gerações imutáveis com fallback. Ainda não existe captura/restauração completa do `System`, integração nos frontends ou slots utilizáveis durante a partida. |
| Auto-save/rotação de backups | Infraestrutura parcial | O armazenamento de save states retém gerações anteriores e recupera uma geração válida; ainda não há snapshot completo, auto-save ou Rewind expostos ao usuário. |

**Evidência principal:** crates/aceris-core/src/video/library.rs (performance_mode e set_performance_mode), frontends/desktop/src/performance.rs, frontends/android/src/performance.rs, frontends/desktop/src/main.rs e frontends/android/src/app.rs.

## 6. Gráficos, áudio e integrações

| Capacidade | Estado | Comportamento observado e limite |
|---|---|---|
| Execução PICA200 de vertex/geometry shader | Parcial | O core captura VSH/GSH e executa o subconjunto implementado de instruções, com bancos de saída, output map, clipping e preparação de draw. A regra de índice de uniforms float VSH/GSH foi alinhada ao campo de 7 bits e à rejeição de índices fora do banco de 96 vetores segundo Azahar; a CI desta revisão ainda aguarda execução. Não há conformidade completa da ISA nem comparação integral com hardware. |
| Proteção de custo do VSH/GSH por draw | Disponível no core | O executor acumula as instruções de todas as invocações VSH/GSH de um draw e recusa o trabalho acima de 16 milhões de instruções. É um limite defensivo do host, não um limite de hardware; não amplia a cobertura da ISA nem comprova desempenho/compatibilidade. |
| Tradução experimental de vertex shaders para WGSL | Parcial — experimental | `PicaVertexShaderProgram::to_wgsl` gera um helper WGSL backend-neutral para o subconjunto aritmético implementado, MOVA/endereçamento relativo, CMP, IFU/IFC aninhados e CALL/CALLC/CALLU com chamadas acíclicas limitadas a quatro níveis. Há testes que submetem a fonte ao parser/validator Naga, mas a execução desses testes ainda aguarda CI. Recursão, profundidade acima do limite, JMPC/JMPU para trás ou que cruzem limites estruturados, LOOP, BREAK e emissão geométrica ainda são recusados. O helper não possui `@vertex`, ABI de atributos/output map nem integração com `wgpu`; portanto não executa shaders na GPU host. CI da revisão pendente. |
| Rasterização PICA200 em software | Parcial | Há caminho guest-driven de draw para rasterização CPU com texturas ETC, TEV, iluminação, fog, alpha, depth/stencil, blend/logic e shadow-map. A cor de vertex shader agora recebe abs+saturação antes da interpolação conforme Azahar. Ainda faltam GAS volumétrico, multisample, precisão integral de rounding/temporização e validação visual em hardware e jogos comerciais. |
| Seleção das unidades PICA realmente amostradas | Disponível no pipeline de software | Política Rust independente da referência Azahar-RF: considera os operands efetivamente consumidos por cada operação TEV, os seletores de bump/shadow e os enables de hardware; deixa descritores não referenciados sem decodificação. O caminho ProcTex permanece separado. Foram adicionados testes unitários e uma regressão de integração; a CI desta revisão ainda precisa concluir. |
| Rasterização PICA200 acelerada em GPU host | Não disponível | wgpu/OpenGL/Vulkan apresentam o LCD final, mas ainda não recebem draws PICA como pipelines nativos com sincronização de render targets, texturas, depth/stencil e readback. O rasterizador CPU continua sendo o caminho de referência e fallback. |
| Presenter de GPU do host | Parcial | aceris-graphics usa wgpu para upload/apresentação do framebuffer LCD já composto; não substitui o rasterizador PICA200 guest. |
| Fallback CPU de apresentação | Disponível | O desktop mantém caminho CPU quando o presenter não pode ser usado. |
| Resolução interna ampliada | Não disponível | Não há opção funcional de resolução interna ampliada para PICA200. |
| Filtros de textura/AA/shader cache | Não disponível como opção de usuário | Não expor controles que não tenham efeito real e testes de regressão. |
| Substituição de texturas | Não disponível | Não existe carregamento de pacotes locais, associação por Title ID/hash ou cache de texturas substituídas. |
| VSync/limitador de quadros configuráveis | Não disponível como opção de usuário | Ritmo de renderização dos hosts não equivale a um painel de configuração de sincronização. |
| Sink de áudio desktop/Android | Parcial | Existem saídas de host ALSA/WinMM/AudioQueue/AAudio. No Android, escritas AAudio parciais são mantidas em fila limitada e erros/descartes aparecem no diagnóstico; o caminho de áudio guest continua em desenvolvimento e Sound.init ainda não foi confirmado em homebrew após a correção HLE. Não há áudio audível confirmado em aparelho físico. |
| Volume/dispositivo/latência em UI | Não disponível | Não há controle completo na interface. |
| Relatórios de diagnóstico exportáveis | Não disponível | Há logs locais e mensagens de falha; não há prévia sanitizada e exportação controlada pelo usuário. |
| Cheats | Parcial — execução por título, persistência e carga automática; sem editor visual | O motor próprio executa códigos habilitados ao fim de cada quadro pela memória virtual ARM11. `CheatStore` salva arquivos versionados separados por Title ID em `.aceris`; desktop e Android carregam a configuração ao abrir o jogo (Android também ao reiniciar). Ainda faltam editor visual, importação pela interface, metadados de origem e integração de salvamento automático dos toggles do futuro editor. |
| Substituição de textura | Não disponível | Sem pipeline de substituição apresentado ao usuário. |
| Câmera, microfone, sensores, NFC e multiplayer | Não disponível | Requerem HLE, integração da plataforma, permissões e validação específica. |
| HLE `gsp::Gpu` | Parcial | Registro de clientes, direitos de renderização, relay queues, comandos de fila GX, transferências e scanout LCD têm implementação própria. `SetLcdForceBlack`, `ImportDisplayCaptureInfo`, `ResetGpuCore` (preto + reapply, sem reset PICA de baixo nível), `SaveVramSysArea`/`RestoreVramSysArea` (backup em dois estágios e IPC suspensa até VBlank) e `SetPerfLogMode`/`GetPerfLog` estão implementados com testes. O log mede PDC por período ARM11; latências PPF/P3D/DMA/PSC ainda não modeladas. Validação em hardware e outras diferenças de sincronização pendentes. |
| HLE `ndm:u` | Parcial | Modela estado exclusivo, bloqueio, suspensão aninhada dos quatro daemons e intervalos; não executa networking nem daemons online. Comandos não suportados são registrados e retornam erro, sem sucesso genérico. |
| HLE `mcu::HWC` | Parcial | `GetBatteryVoltage`, `GetBatteryLevel` e `SetInfoLEDPattern` estão roteados para o mesmo `BatteryState`/`McuRtc` do PTM. A tensão é estimada por nível de carga e flag de carregamento; percentual é aproximado pelos cinco níveis lógicos. Comandos de registradores, LEDs de power/Wi-Fi/câmera/3D, volume, RTC e versão de firmware permanecem sem handler. |
| HLE `ptm:sysm` | Parcial | Responde consultas de bateria/charge, tampa, passos, modelo O3DS e flag de encerramento. Os comandos LED 0x0801–0x0804 usam o estado `McuRtc` próprio do core (32 índices RGB, interpolação 512 Hz, status e padrão de bateria crítica). Permanecem pendentes operações de energia/suspensão, leitura da bateria física pelo host, apresentação RGB no frontend e persistência RTC em save states. |
| HLE `gsp::Lcd` | Não disponível | O endpoint pode ser aberto, mas seus comandos ainda não têm implementação; eles deixam diagnóstico em `unhandled_requests()` e não retornam falso sucesso. |
| Sincronização em nuvem/conquistas | Não disponível | Sem integração online habilitada na experiência do usuário. |

**Evidência principal:** crates/aceris-graphics/src/lib.rs, frontends/desktop/src/audio.rs, frontends/android/src/aaudio.rs, crates/aceris-core/src/csnd.rs, crates/aceris-core/src/dsp.rs e docs/FRONTENDS.md.

## 7. Plataforma, acessibilidade e confiabilidade

| Capacidade | Estado | Comportamento observado e limite |
|---|---|---|
| SVC GetResourceLimit (0x38–0x3A) | Disponível para os 10 tipos ABI | Consulta limites do perfil APPLICATION 64 MiB e uso atual de COMMIT, threads, eventos, mutexes, semáforos, timers, shared memory e address arbiters. Priority e CPUTime têm valores de perfil explícitos. Isso não significa que todas as quotas já sejam impostas por cada caminho de alocação. |
| ControlMemory ALLOC/MAP/UNMAP/PROTECT | Parcial, heap regular e aliases | ALLOC aceita endereço fixo ou `addr0 = 0` com first-fit page-aligned. MAP/UNMAP cria e remove aliases de heap; as quatro combinações R/W são válidas. PROTECT altera permissões de uma alocação inteira de heap ou de um alias compartilhado e invalida caches. Proteção de subfaixas, memória linear/estática, `MEMOP_RESERVE`, regiões especiais e validação em hardware continuam pendentes. |

| Capacidade | Estado | Comportamento observado e limite |
|---|---|---|
| UI compartilhada em Rust | Disponível | Biblioteca e modelo de UI compartilhados; hosts recebem eventos e apresentam o frame. |
| Seletor nativo de diretórios desktop | Não disponível | Configuração atual pede caminho digitado. |
| Android SAF e permissões persistentes | Não disponível | A biblioteca trabalha com caminhos de filesystem; URIs de documentos não são tratadas como origem do scanner. |
| Ciclo de vida Android | Parcial/não validado em hardware | NativeActivity trata callbacks de janela, foco, pause/resume e fila de input; FRONTENDS.md registra ausência de execução em aparelho físico. |
| Temas e cores do launcher | Disponível no launcher | 12 temas próprios e 6 cores de destaque, com persistência nas preferências da interface. Isso não equivale a um conjunto de temas claro/escuro completo para todo o produto. |
| Fundos da Home | Disponível no launcher | Degradê, aurora, ondas, bolhas, estrelas, papel de parede e fundo simples; papel de parede escolhido pelo usuário depende do seletor desktop. Imagens e quadros de animação são arquivos locais, não assets do Azahar. |
| Idioma do launcher | Parcial — seletor disponível | O launcher permite Português (Brasil), inglês e espanhol. A cobertura deve ser validada em todas as páginas, avisos e diálogos antes de anunciar localização integral do aplicativo. |
| Tipografia e acessibilidade visual | Parcial | Há quatro opções de tipografia, escurecimento de fundo, controle de animações, barra de status e dicas de botões. Escala independente de texto/UI, alto contraste e perfis de acessibilidade ainda não estão disponíveis. |
| Navegação completa sem mouse | Parcial | A biblioteca recebe alguns comandos direcionais/confirmar; não existe cobertura de teclado/controle para todos os menus e páginas. |
| Mensagens de erro | Parcial | Há status na biblioteca e diagnóstico de falhas de execução/carregamento; não existe centro de ajuda, histórico estruturado ou ação contextual abrangente. |
| Atualizador integrado | Não disponível | Não há fluxo integrado de atualização/canais/changelog. |
| Hardware Android real | Não validado | Build APK/ARM64 na CI não comprova instalação, renderização, toque, áudio ou desempenho em aparelho. |
| Hardware desktop real | Parcial/depende de matriz manual | Backends e builds por SO constam da documentação; drivers GPU, áudio e controles precisam validação em equipamentos reais. |

**Evidência principal:** frontends/android/src/native_activity.rs, frontends/android/src/app.rs, frontends/desktop/src/main.rs, crates/aceris-core/src/video/library.rs e docs/FRONTENDS.md.

## 8. Regras de exposição na interface

1. Não apresentar .CIA como "Instalar" enquanto não existir instalação persistente com validação, atualização e remoção.
2. Não chamar a escala de apresentação de resolução interna ampliada.
3. Não chamar save data/extdata de save state.
4. Não apresentar contagem de frames apresentados pelo host como FPS guest.
5. Não apresentar Circle Pad no modelo de entrada como editor de gamepad pronto.
6. Não apresentar detecção de mídia externa como configuração universal de áudio.
7. Não expor gráficos avançados, cheats, Rewind, filtros, texturas, sensores, câmera ou serviços online antes de existir implementação integrada e testada.
8. Indicar quando a função estiver limitada a uma plataforma, backend, formato ou classe de arquivo.
9. Mostrar claramente quando uma opção pode causar incompatibilidade, especialmente Fast Memory.
10. Atualizar esta matriz junto ao código sempre que uma funcionalidade mudar de estado.

## 9. Próximas lacunas bloqueadoras

A sequência deve continuar alinhada a docs/PRODUCT_IMPLEMENTATION_PLAN.md:

1. Origem de arquivos multiplataforma que suporte caminhos desktop e URIs SAF no Android.
2. Seleção nativa de pasta e persistência das permissões concedidas.
3. Varredura com progresso, cancelamento e relatório de rejeições.
4. Identidade de título/arquivo que permita metadados e perfis por jogo sem colisões.
5. Modelo comum de ações de entrada e perfis antes do editor visual.
6. Menu de pausa real, com coordenação segura da sessão, antes de expor ações durante a partida.

A matriz é um retrato conservador do código, não uma promessa de compatibilidade de jogos.


## 10. Revisão visual e referência Azahar — 29/11/2026

A Home do Aceris tem uma especificação dedicada em [UI_REDESIGN.md](UI_REDESIGN.md). O protótipo do mantenedor é a referência de composição: rail vertical, título em destaque, shelf horizontal de capas e comandos contextuais no rodapé. O Azahar não é a referência da identidade visual da Home.

A atualização do inventário de recursos visíveis do Azahar, com a comparação Aceris e as prioridades de adoção, está em [AZAHAR_FEATURE_AUDIT_2026-11.md](AZAHAR_FEATURE_AUDIT_2026-11.md). Esta auditoria não autoriza copiar código ou assets.


## 11. Atualização da interface e dos cheats — 02/12/2026

O HEAD revisado nesta data é `0961d944e5bef617f1821dfe04741f3a2cd687eb`.

- **Personalização do launcher:** seletor de idioma PT-BR/inglês/espanhol; 12 temas; 6 cores de destaque; fundos Degradê, Aurora, Ondas, Bolhas, Estrelas, Papel de parede e Sem papel de parede; escurecimento do fundo; animações; barra de status; dicas de botões; quatro fontes (Nunito, Inter, Atkinson Hyperlegible e Aceris Pixel). O seletor de pasta de papéis de parede é limitado ao desktop.
- **Categorias atuais de configuração:** Biblioteca, Desempenho, Controles e Personalização. A página não representa ainda as categorias completas de sistema, gráficos e áudio que um emulador maduro pode oferecer.
- **Cheats:** parser/interpretador próprio integrado ao fim do quadro e à memória virtual ARM11; definições separadas por Title ID, persistência local versionada e carregamento automático no desktop/Android. A interface de gerenciamento, importação pela UI e gravação automática após alterações no futuro editor ainda não existem.
- **Integração por título:** os overrides de layout e de controles virtuais já têm identidade/Title ID e herança em escopos específicos; isso ainda não constitui um gerenciador universal de configurações por jogo.
- **Verificação:** o workflow CI mais recente associado ao HEAD listado acima concluiu com sucesso. Esse resultado não valida execução de jogos comerciais nem funcionamento físico em todos os dispositivos.

A matriz separa deliberadamente código presente, interface exposta e validação física. Uma opção só deve ser classificada como disponível quando produzir o efeito declarado no fluxo real.


## 12. Persistência de cheats por título — 02/12/2026

No HEAD `a9f51a703ddde5d62c62f7f1f01c9a0a7ce4f49e`:

- `crates/aceris-core/src/cheat_store.rs` implementa `CheatStore`, com arquivo independente por Title ID validado, cabeçalho e versão Aceris próprios, confirmação de que a identidade dentro do arquivo corresponde ao título solicitado, limite de 1 MiB, 256 entradas e 16.384 instruções.
- O nome do arquivo contém somente dígitos hexadecimais e separadores fixos, sem caminho ou nome de jogo controlado pelo usuário. O formato é `.aceris/cheats_<TitleID>_v1.txt`.
- A gravação usa arquivo temporário no mesmo diretório e rename; erros de parsing, identidade incompatível, codificação inválida ou limites excedidos não substituem a configuração carregável.
- `System` oferece carregar, salvar e excluir o conjunto de cheats do título ativo.
- Desktop e Android carregam o conjunto salvo após a preparação do executável; Android também faz a carga no caminho de reinício.
- **Ainda não é um gerenciador completo:** faltam tela de listagem/edição, importação por seletor de arquivo, informação de origem, ações de desativar tudo e persistência automática dos toggles do editor quando este existir.

**Validação observada nesta revisão:** Android ARM64 concluiu o job de build, incluindo o app, benchmark e exemplo de perfil de memória. No CI do mesmo HEAD, Rustfmt e build do workspace passaram em Ubuntu e Windows; os testes completos de workspace ainda estavam em execução e o job macOS aguardava runner na última consulta. Não interpretar essa evidência como validação manual em aparelhos físicos ou como compatibilidade de jogos comerciais.


## Atualização HLE GSP e PTM/MCU — 23/12/2026

- **GSP:** Save/Restore suspende a thread chamadora até o VBlank, onde ambos os painéis são aplicados e a resposta IPC é escrita antes de acordar a thread. O reset continua parcial porque a referência também não realiza reset PICA de baixo nível em `DoResetGpuCore`.
- **PTM/MCU:** `ptm:sysm` implementa os quatro comandos LED 0x0801–0x0804 com o RTC do núcleo: 32 posições RGB, interpolação por canal, repetição/status e padrão vermelho para bateria crítica, avançado por tempo virtual em ticks de 512 Hz. `ptm:u`, `ptm:play` e `ptm:gets` agora têm sessões distintas; `GetSystemTime` só responde em `ptm:gets`, e comandos nulos de alarme/pedômetro não recebem sucesso fictício. Consultas de bateria usam o mesmo `BatteryState` publicado na shared page. Faltam leitura da bateria física nos frontends, exibição RGB e persistência do RTC em save states. O endpoint MCU HWC permanece parcial, com três comandos ativos e o restante dos registradores/controles ainda ausente.

- **GSP performance log:** comandos 0x11/0x12 agora retornam os sete pares de delta/sum no layout documentado. O Aceris registra a cadência PDC a partir do clock ARM11; outros tempos seguem zero enquanto seus atrasos de dispositivo não forem modelados.
