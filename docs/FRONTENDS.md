# Frontends PC e Android

Para consultar a distinção entre suporte do core, recursos parcialmente integrados e opções realmente expostas ao usuário, veja a [Matriz de capacidades reais](CAPABILITY_MATRIX.md). A ordem de implementação está no [Plano de implementação do produto](PRODUCT_IMPLEMENTATION_PLAN.md). A arquitetura planejada para pastas locais e Android SAF está em [FILE_SOURCE_ARCHITECTURE.md](FILE_SOURCE_ARCHITECTURE.md).


Este documento descreve o estado atual dos hosts do Aceris. O núcleo de emulação continua independente de plataforma e é compartilhado entre desktop e Android.

## Contrato obrigatório de navegação por plataforma

A identidade visual, as telas, os dados da biblioteca e as ações do produto são compartilhados; **o modelo de navegação não é compartilhado entre PC e Android**. Cada frontend traduz seus próprios eventos para as ações do Aceris. Não se deve fazer uma plataforma herdar atalhos, gestos, foco ou feedback de entrada exclusivos da outra.

- **PC:** navegação própria de desktop por teclado, mouse e gamepad. Mantém hover do ponteiro, foco de teclado/controle independente, atalhos de teclado, clique de mouse, roda de rolagem e diálogos nativos do sistema para escolher pastas. Não deve depender de alvos de toque, gestos Android, botão Voltar do sistema ou teclado virtual de toque.
- **Android:** navegação própria de toque, com alvos ampliados, toque único para selecionar/ativar, deslizes para percorrer conteúdo, multitouch quando a ferramenta exigir, teclado virtual integrado quando necessário e ação Voltar do Android para retornar entre camadas/telas. D-pad e gamepads conectados são entradas auxiliares adaptadas ao comportamento Android; não ativam atalhos de teclado do desktop. O botão Voltar do sistema não deve trocar os indicadores de navegação para o modo teclado.
- **Compartilhamento permitido:** geometria visual, componentes desenhados, cores, tipografia, estado da biblioteca, persistência e operações de produto. **Compartilhamento que exige cuidado:** hit-testing e ações; use adaptadores específicos do host (`click_responsive` no desktop e `click_responsive_touch` no Android) quando a semântica for diferente.

Uma mudança em navegação deve incluir testes para o frontend afetado e, quando tocar em código compartilhado, testes de não regressão para o outro host. A semelhança visual não é motivo para unificar comportamentos de entrada.

## Desktop

- O frontend desktop possui backends de janela X11 (Linux), Win32 (Windows) e Cocoa (macOS), além de sinks de áudio ALSA, WinMM e AudioQueue/CoreAudio, respectivamente.
- A biblioteca usa canvas próprio. Durante a execução de um jogo, as telas 400×240 e 320×240 são apresentadas lado a lado; a janela volta ao layout da biblioteca ao encerrar o jogo.
- O presenter `aceris-graphics` usa `wgpu` para enviar os frames LCD já compostos ao host GPU. Ele acelera upload/apresentação, não substitui o rasterizador PICA200 do core nem executa DRAWARRAYS/DRAWELEMENTS.
- O crate `aceris-gl` mantém um contexto EGL/OpenGL offscreen independente. Ele não está integrado ao `System` como rasterizador PICA.

### Entrada por gamepad físico

O desktop usa um adaptador Rust baseado em GilRs nos backends Windows, Linux e macOS. Durante o jogo, o Aceris acompanha a conexão/desconexão e lê o primeiro gamepad conectado; o estado dos botões é combinado com o teclado para que um dispositivo não solte uma tecla que continua pressionada no outro. O mapeamento-base usa A/B/X/Y, D-pad, L/R, Start/Select e o stick esquerdo para o Circle Pad. Ainda não há seletor de dispositivo, mapeamento personalizado, perfis por controle ou validação com hardware físico.

A deadzone global pode ser ajustada em Configurações: 8%, 12%, 16%, 20% ou 24% (padrão 16%). O valor versionado é salvo em `.aceris/gamepad_settings_v1.txt` e aplicado ao próximo movimento do analógico, no desktop e no Android. Não há curva de sensibilidade nem inversão configurável.

## Android NativeActivity

O aplicativo Android usa `frontends/android`, com NativeActivity e lógica do host em Rust. A interface compartilhada mostra a biblioteca, navegação, Favoritos, Recentes e Configurações. A atividade é fixa em paisagem (`android:screenOrientation="landscape"` no manifesto): girar fisicamente o celular não abre um modo retrato. O layout dos dois LCDs emulados é uma configuração separada da orientação do aplicativo; o padrão no Android é Lado a lado, e os outros cinco arranjos continuam selecionáveis dentro da janela horizontal.

O workflow **Build Android APK** compila e empacota um APK debug ARM64. Isso confirma geração do artefato, não valida instalação, renderização, toque, áudio ou desempenho em um aparelho real. O estado de teste e os passos de instalação estão em [ANDROID_DEVICE_TRIAL.md](ANDROID_DEVICE_TRIAL.md).

### Biblioteca e arquivos aceitos

O core compartilha `System::load_executable_file` entre os hosts. O scanner da biblioteca lista:

- `.3ds` e `.cci` para imagens NCSD descriptografadas (NCCH NoCrypto);
- `.cia` para contêineres com conteúdo de boot em claro e NCCH NoCrypto; o Aceris inicia diretamente esse conteúdo, mas ainda não instala títulos de forma persistente;
- `.3dsx` para homebrew.

A presença de um CIA na biblioteca **não significa instalação persistente, gerenciamento de atualizações ou suporte a conteúdo criptografado**. O carregador continua validando o arquivo ao iniciar e apresenta um diagnóstico quando o conteúdo não é compatível. Desktop e Android agora inicializam a biblioteca com `Library::from_scan_settings`, carregando as raízes e a opção de recursão gravadas em `.aceris/library_scan_v1.txt`, dentro da pasta de dados da biblioteca; se a configuração estiver ausente ou inválida, usam a pasta de jogos original sem recursão. A página Configurações permite adicionar uma pasta digitando seu caminho, remover raízes existentes e alternar a busca em subpastas. A pasta precisa existir e estar acessível ao processo antes de ser cadastrada. No Android, a ação de importar pasta também abre um navegador local escrito em Rust quando o acesso ao armazenamento compartilhado está liberado; ele permite navegar por toque, D-pad ou controle e cadastrar a pasta atual. O navegador permanece limitado à raiz de armazenamento externo visível ao processo e não substitui a seleção SAF de provedores de documentos ou arquivos em nuvem. O teclado virtual continua incluindo `/` e `.` para caminhos manuais.

### Política de criptografia

O caminho normal de lançamento agora aceita material criptográfico fornecido pelo próprio usuário. Desktop e Android leem os arquivos opcionais abaixo, sem alterá-los, em `<diretório de dados dos jogos>/.aceris/sysdata/`:

- `aes_keys.txt`: entradas `slot0xNNKeyX` para os keyslots NCCH e `common0` a `common5` para as KeyY comuns dos tickets. `slot0x3DKeyX` também alimenta o store de chaves comuns do CIA.
- `seeddb.bin`: banco de seeds por Title ID, usado somente quando o NCCH declara Seed Crypto.

O carregador Rust valida o texto/hexadecimal, rejeita entradas duplicadas e slots fora da faixa, interpreta a SEEDDB e mantém o material nos stores em memória durante a abertura. O diretório pode ficar vazio: NoCrypto NCSD/CIA e 3DSX continuam funcionando sem chaves. Se um arquivo presente estiver ilegível ou malformado, a abertura apresenta diagnóstico em vez de ignorá-lo silenciosamente. Os valores das chaves não são escritos nos logs ou na saída Debug.

Para NCSD/CCI, o loader resolve os keyslots NCCH. Para CIA, resolve separadamente a criptografia externa AES-CBC do conteúdo selecionado pelo TMD e a criptografia interna AES-CTR do NCCH. Isso permite preparar o processo guest a partir de conteúdo criptografado quando os dados necessários foram fornecidos pelo usuário; ainda não significa que qualquer título comercial esteja validado. Não há instalação persistente de CIA, gestão de updates/DLC ou suporte a ROM Bundles.

Quando o conteúdo declara RomFS, o caminho de CIA também reabre a faixa do conteúdo a partir da fonte validada, remove AES-CBC externo e AES-CTR interno quando necessários, confere o hash do superbloco NCCH e a cadeia IVFC e mantém um leitor Level 3 sob demanda para `fs:USER`. O RomFS não é copiado integralmente para RAM. Esse fluxo possui fixture sintética de teste; ainda não foi confirmado com um jogo comercial real.

Aceris não descobre, incorpora, baixa, gera nem distribui chaves ou seeds. Não coloque `aes_keys.txt`, `seeddb.bin`, tickets, certificados ou qualquer material secreto no Git, CI, issues ou releases. O carregamento direto de CIA também não equivale à instalação persistente de títulos.

### Apresentação e gráficos

O frontend mantém uma referência adicional de `ANativeWindow` enquanto a surface está ativa. O presenter host pode usar Vulkan ou OpenGL ES quando disponível e conserva o caminho CPU como fallback. A apresentação recebe o framebuffer LCD já composto pelo core.

A apresentação Android ainda precisa de validação física em diferentes GPUs/drivers. Um build ARM64 ou APK concluído não demonstra que a surface, o driver ou o ritmo de quadros funcionam corretamente no dispositivo do usuário.

### Entrada e controles

A NativeActivity recebe eventos nativos de tecla, movimento/toque e eventos de joystick e encaminha o estado de entrada ao core. O mapeamento-base de teclas cobre D-pad, A/B/X/Y, L1/R1, Start e Select. o stick secundário (AXIS_Z/AXIS_RZ) alimenta o C-stick e ZL/ZR chegam ao guest pelo `ir:rst` (anel de entradas portado do Azahar, atualizado uma vez por quadro; sem validação em aparelho). Para eventos de joystick, o eixo primário X/Y é convertido para o Circle Pad (±156), com inversão de Y e deadzone global configurável em 8%, 12%, 16%, 20% ou 24% (padrão 16%), persistida em `.aceris/gamepad_settings_v1.txt`. O core publica botões e touchscreen pelo HID guest quando o título requisita os handles/memória compartilhada. Um ensaio headless com o homebrew Cookie Clicker demonstrou que toques injetados podem percorrer HID → guest → gameplay → PICA/LCD; isso não equivale à validação física de toque ou gamepad.

A NativeActivity consulta o inventário `InputDevice` do Android a cada 500 ms para registrar conexões/reconexões e reconciliar remoções; falhas JNI não são tratadas como desconexões. Os eventos agora mantêm estado por ID do dispositivo: botões digitais são agregados sem liberar uma tecla enquanto outro controle ainda a mantém pressionada, e a remoção/cancelamento de um dispositivo libera somente sua contribuição. Como o 3DS possui um único Circle Pad, o analógico segue o controle não neutro que se moveu mais recentemente; L/R analógicos são combinados independentemente entre os controles. A limpeza de pausa, perda de foco e troca da fila também descarta o estado por dispositivo. **Limitação restante:** perfis e remapeamento ainda são globais, a seleção de prioridade do Circle Pad não equivale a dois analógicos independentes, e o uso simultâneo ainda precisa de validação física com dois controles Android reais. Os testes unitários cobrem agregação, liberação isolada e fallback analógico, mas não substituem essa validação em aparelho.

A C ABI também oferece renderização e hit-test para uma camada de controles virtuais. Remapeamento, seleção/perfis de dispositivos, eixos adicionais, gatilhos e a combinação completa de múltiplos dedos, gamepad virtual e gamepad físico ainda precisam de uma rodada específica de validação no aparelho.

### Menu rápido durante a partida (PC e Android)

- **Android:** a tela do jogo mostra um botão discreto **MENU** no canto superior direito; a tecla/gesto Voltar também abre o painel. Tocar no botão MENU é consumido pela interface e não é encaminhado como toque da caneta ao jogo.
- **PC:** Esc abre e fecha o painel rápido. A escolha é navegável por setas/Enter e mouse. O atalho ainda é fixo; personalização de atalhos permanece pendente.
- O painel apresenta Continuar, Reiniciar, Voltar à biblioteca, Alterar layout, Trocar telas, Padrão global e Capturar tela no desktop; no Android também inclui Restaurar controles, Escopo dos controles, Editar controles e Diagnóstico. Reiniciar recria a sessão do mesmo arquivo; Voltar à biblioteca encerra a sessão atual. Ambas as ações exibem confirmação preventiva de que o progresso não salvo pelo próprio jogo pode ser perdido; o Aceris ainda não detecta automaticamente um estado de progresso não salvo.
- **Alterar layout** e **Trocar telas** oferecem seis modos: Lado a lado, Vertical, Superior ampliada, Inferior ampliada, Somente superior e Somente inferior. No desktop, a janela acompanha o canvas do modo; no Android, todos os modos são compostos dentro da surface horizontal. O modo Vertical organiza os dois LCDs um sobre o outro, mas não gira a interface nem o aparelho para retrato. A troca preserva a identidade física do LCD inferior para o stylus. As preferências globais por orientação de viewport e os overrides por título são salvos em `.aceris/screen_layout_preferences_v2.txt`; no Android, somente o perfil de viewport horizontal é utilizado. O formato v1 é lido como migração automática. NCSD/CCI e CIA usam identidade Title ID validada; 3DSX sem identidade herda o perfil global. A ação **Padrão global** remove os overrides do título atual sem alterar os padrões globais.
- Enquanto o painel está aberto, o frontend continua processando eventos e redesenhando o último scanout; não chama o próximo passo de emulação guest. Ao abrir o painel, o Android solicita pausa, aguarda a transição e limpa a fila AAudio antes de retomá-la com `requestStart`; o fluxo também é pausado e limpo quando a NativeActivity vai para segundo plano. No PC, a fila host é descartada pelo backend (ALSA `drop`/`prepare`, WinMM `waveOutReset` e AudioQueue `Stop` imediato), e o resampler desktop reinicia seu histórico.
- **Capturar tela:** salva a composição atual dos LCDs como PNG, sem incluir o painel do menu nem os controles virtuais. O menu apresenta confirmação de sucesso/erro. No Android grava em `<pasta de dados do app>/.aceris/screenshots`; no desktop grava em `<pasta de configurações>/screenshots` e imprime o caminho no terminal. Ainda não há diálogo para escolher destino, publicação na galeria/SAF ou validação física.
- **Diagnóstico:** ativa um painel durante a partida com PC do ARM11, número e primeira requisição IPC não tratada e, quando a coleta opt-in está ativa, resumo de FPS apresentado e tempos do host. No Android, também mostra estado AAudio, frames solicitados/aceitos, escritas parciais, descartes da fila e erros agregados por segundo. Esses dados não representam velocidade guest; métricas de guest ainda não estão disponíveis.
- Save states, Rewind, cheats, remapeamento de controles físicos e atalhos configuráveis ainda não são ações utilizáveis. O Android já lê o eixo primário X/Y de controles USB/Bluetooth e normaliza para o Circle Pad com deadzone de 16%, mas essa entrada ainda precisa de testes físicos e perfis/remapeamento.
- Esta primeira implementação ainda precisa passar pela CI e por testes visuais/entrada/áudio em PC e aparelho Android físico.


### Áudio e ciclo de vida

O host Android usa AAudio. Há lógica para classificar a saída do Aceris como áudio de jogo e reduzir a própria saída enquanto outra mídia externa está ativa, sem identificar o player ou ler metadados da faixa. O host também pausa e limpa explicitamente a fila ao abrir o menu rápido ou ao ir para segundo plano; ao retomar, inicia o stream sem as amostras antigas. Escritas parciais mantêm os frames restantes em uma fila limitada a 100 ms e tentam entregá-los nos quadros seguintes; o excedente mais antigo é descartado para limitar a latência. O overlay de diagnóstico exibe os contadores e erros do AAudio. A existência do sink não significa que o áudio do console esteja correto: a inicialização de áudio do homebrew de teste ainda apresenta falha e não há confirmação de saída audível.

O ciclo de vida de NativeActivity, pause/resume, destruição e recriação de surface, permanência em paisagem mesmo quando o aparelho é girado fisicamente e monitoramento de mídia devem ser testados em aparelho físico. A CI não substitui esse teste.

## Contratos compartilhados de UI

- A UI e a biblioteca são desenhadas em Rust e usam a mesma identidade visual no desktop e Android.
- Nas páginas Jogos, Favoritos, Recentes e Homebrew, a biblioteca horizontal oferece alternância funcional entre Grade e Lista. A navegação vertical acompanha o modo escolhido e, na Lista, os alvos de toque/clique correspondem às linhas renderizadas. A visualização e a ordenação A–Z/Z–A são persistidas em `.aceris/library_preferences_v1.txt`, com formato versionado e retorno aos padrões seguros quando o arquivo está ausente ou inválido; essas preferências são globais da biblioteca, não perfis por jogo.
- A pesquisa filtra o catálogo em memória por título, nome do arquivo e caminho, com comparação sem distinção de caixa/acentos. Android recebe Unicode do NDK para teclados físicos e oferece teclado virtual Rust básico para toque. Desktop usa os eventos de texto nativos de X11, Win32 e AppKit. O teclado virtual tem letras latinas, espaço, apagar, limpar e OK; não é um IME completo.
- Fundos personalizados podem ser fornecidos ao renderer como quadros RGBA8 400×480. A ABI não decodifica vídeos nem retém ponteiros do host após a chamada.
- A ABI preserva helpers de orientação/geometria e de controles virtuais para hosts que optem por usá-los. O aplicativo Android atual é horizontal; não se deve inferir que todos os modos de orientação oferecidos pela ABI estejam expostos na interface.
- Favoritos e Recentes são persistidos em arquivos da pasta de dados do Aceris usando identificadores derivados do caminho completo, evitando colisões entre arquivos com o mesmo nome em pastas diferentes. Registros antigos, baseados somente no nome, são migrados para a pasta de jogos original. Metadados/capas reais, seleção SAF, perfis por jogo, editor de controles e temas alternativos permanecem como trabalho futuro.

- As páginas Jogos, Favoritos, Recentes e Homebrew oferecem filtro por extensão (.3DS, .CCI, .CIA, .3DSX), além da opção Todos. O filtro é compartilhado pela biblioteca Rust e funciona nos layouts responsivos do desktop em retrato e paisagem e no Android em paisagem. Ele classifica pelo nome do arquivo, não valida conteúdo; em particular, filtrar .CIA não significa que o Aceris ofereça instalação persistente de títulos.

## Modo Desempenho (opcional)

Configurações da biblioteca → **MODO DESEMPENHO**. A escolha é salva em
`<pasta de configurações>/performance_mode.txt` (`1`/`0`) e aplicada com
`System::set_fast_memory(true)` antes de carregar o próximo jogo, tanto no
Android quanto no desktop. No desktop, `ACERIS_FAST_MEMORY=1` também ativa o
modo, e o benchmark aceita `--fast-memory`. O padrão continua sendo o modelo
preciso de D-cache (docs/PERFORMANCE_LOW_END_PLAN.md). O modo é mais rápido,
mas pode quebrar jogos que dependem da incoerência do cache.

## Estado de validação

| Área | Evidência atual | O que falta |
|---|---|---|
| Desktop | Backends X11, Win32 e Cocoa; build/testes na CI | Execução visual/áudio em cada SO e GPU física |
| Android ARM64 | Biblioteca nativa e APK debug empacotado pela CI | Instalação e teste em aparelho real |
| Input guest | HID para botões/toque; ensaio headless Cookie Clicker | Touchscreen físico, multi-touch e gamepads |
| Áudio | Sink AAudio com fila limitada e contadores de escrita; motor DSP/CSND em evolução | Reexecutar Sound.init e confirmar áudio audível em aparelho físico |
| GPU host | Presenter wgpu com fallback CPU | Validar drivers/surfaces em hardware real |
| PICA200 | Rasterização CPU e cadeia guest-driven demonstrada | Fechar recursos pendentes e validar imagens contra hardware |

O resultado headless do Cookie Clicker demonstra gameplay básico em um cenário controlado, mas o desempenho medido anteriormente ficou em aproximadamente 3,5 quadros/s. Não é desempenho jogável em tempo real e não comprova compatibilidade com jogos comerciais.
