# Plano de paridade funcional com emuladores 3DS maduros

> Revisão em 09/12/2026. Azahar 2127.1 é a referência principal. Além de comportamento, documentação e testes próprios, pequenos trechos do Azahar podem ser transpostos para Rust conforme docs/REGRAS_PARA_IA.md, com auditoria de licença por arquivo, cabeçalhos de atribuição, testes diferenciais e registro em docs/AZAHAR_PROVENANCE.md. Todo o produto permanece em Rust.

## Objetivo

Reduzir o tempo até o primeiro jogo comercial jogável, usando documentação pública independente, recursos visíveis do Azahar, sua lista pública de compatibilidade e testes próprios do Aceris para identificar lacunas. Não é necessário reproduzir toda a interface ou todos os recursos avançados antes de conseguir executar um jogo.

## Limites de referência

Permitido:
- Comparar recursos visíveis e resultados reproduzíveis em Azahar, AzaharPlus e Panda3DS.
- Consultar documentação pública independente de ARM/3DS, formatos, serviços, APIs e comportamento de hardware.
- Transpor pequenos trechos de código do Azahar para Rust somente no escopo definido em docs/REGRAS_PARA_IA.md, com revisão da licença do arquivo, preservação dos avisos, atribuição no código e ledger de proveniência.
- Usar projetos assistidos por IA como exemplos de processo de testes e validação, sem tratar isso como autorização para incorporar seu código.

Não permitido:
- Copiar subsistemas completos sem mapear dependências, contratos e diferenças de arquitetura.
- Usar código, shaders, testes, fixtures ou assets de Panda3DS, AzaharPlus, PPSSPP ou outros projetos sem autorização e revisão específica de licença.
- Incorporar firmware, chaves, jogos ou dados protegidos de terceiros.
- Marcar compatibilidade com base apenas em semelhança visual, boot isolado ou teste sintético.

## Situação observada no Aceris

Base: leitura do código até o commit `a34a7fd93839f98961b4cd50f4dde6c4e6770345` e documentação de estado atualizada em 30/11/2026. Os resultados abaixo distinguem código existente, testes sintéticos e validação manual; não tratam um build como prova de compatibilidade.

- **Loader:** há parser NCSD/CCI, NCCH, ExeFS/RomFS e CIA. AES-CTR, seleção de keyslot, derivação NCCH, verificação/derivação Seed Crypto, store de KeyX por slot e parser de SEEDDB já estão integrados ao core. A nova `UserCryptoConfig` lê `.aceris/sysdata/aes_keys.txt` (KeyX por slot e `common0..5`) e `seeddb.bin`; `System::load_executable_file_with_crypto_config` roteia NCSD/CCI e CIA para os loaders com stores do usuário, e desktop/Android já chamam esse caminho. A CIA resolve também AES-CBC externo via ticket common key e verifica o hash de conteúdo/TMD e a correspondência Title ID/Program ID. Quando o título contém RomFS, o loader reabre uma fonte de conteúdo independente, remove as camadas AES necessárias, confere o superbloco NCCH e a cadeia IVFC e conecta o Level 3 ao `fs:USER` sob demanda; há teste sintético que lê bytes de um RomFS criptografado nas duas camadas. **Ainda falta CI verde no HEAD desta integração e teste manual com NCSD/CIA comerciais criptografados fornecidos pelo mantenedor.** Assinaturas RSA de NCCH, ticket e TMD ainda não são verificadas; CIA install/update/DLC e ROM Bundles não existem.
- **Homebrew real:** o Lua Player Plus Cookie Clicker em CIA NoCrypto executou código ARM11, leu RomFS, enviou trabalho GSP/PICA e produziu uma imagem guest-driven na tela superior no ensaio de 24–25/11. A tela inferior continuou preta; `csndInit()` passou após HLE inicial de `csnd:SND`, mas `Sound.init` ainda falhou em uma etapa interna do runtime. O ensaio de centenas de quadros foi da ordem de 2–3 quadros/s, não gameplay. O CIA de teste continua fora do Git e da CI.
- **Nenhum jogo comercial está comprovado como inicializado ou jogável** no estado documentado. O teste de homebrew não autoriza extrapolar compatibilidade para jogos comerciais.
- **CPU:** ARM11 A32/Thumb, MMU/TLB, cache/write buffer e VFP têm cobertura extensa, mas a auditoria integral da ISA, estados UNDEFINED/UNPREDICTABLE, semântica de alguns coprocessadores e temporização ciclo-a-ciclo não terminou. O cache de blocos Thumb recente tem teste diferencial e microbenchmark sintético; não há ganho de jogo medido.
- **Kernel/IPC:** muitos SVCs, objetos, scheduler cooperativo e caminho `srv:`/GSP existem. O modelo ainda se concentra em uma sessão/processo de aplicação; faltam processos independentes completos, namespaces de handles, transporte genérico request/reply/receive, transferência arbitrária de handles e ciclo de vida integrado.
- **Serviços:** `hid:USER`, `cfg:u`, `apt:U`, `fs:USER`, `ptm:u`, `dsp::DSP` e `csnd:SND` têm implementações de escopo limitado. Há memória PAD/touch e filesystem em diretórios host para classes de arquivo, mas falta demonstrar a sequência ponta a ponta exigida por um título comercial. Valores fixos, comandos ausentes e protocolos ainda não validados são riscos.
- **PICA200:** a referência de software já reúne geometria, fragmentos, texturas 2D/procedurais, TEV, fog, alpha/depth/stencil e blending em diversos caminhos. GAS/shadow, cubemap/projeção, filtros/LOD e layout 32x32 ainda têm lacunas; vários registradores/estágios carecem de validação independente em hardware. `wgpu` OpenGL/Vulkan ainda é presenter das LCDs, não rasterizador PICA.
- **Áudio:** DSP e CSND têm modelos próprios para reprodução PCM/ADPCM e comandos, mas filtros/captura/efeitos e sincronização são parciais. Não há prova de áudio audível de jogo em desktop ou Android físico.
- **Entrada:** existe estado host e HLE básico da memória compartilhada HID para PAD/touch. Ainda falta validar polling/press-release em homebrew/jogo real e controle físico multiplataforma; sensores, campos adicionais e serviços relacionados seguem parciais.
- **Arquivos e saves:** RomFS do aplicativo é legível em caminhos suportados e save/extdata/system-save/SDMC usam diretórios host para operações básicas. Isso não reproduz os formatos, cotas e semântica de armazenamento originais do console; instalação de títulos e persistência comercial ponta a ponta não estão confirmadas.
- **Frontends:** APK ARM64 pode ser construído e verificado em CI; instalação, execução, pause/resume, recriação de superfície, SAF/permissões e áudio precisam de validação em aparelho. Desktop tem código para as plataformas, mas compilação CI não equivale a ensaio físico completo.

## Matriz de lacunas por prioridade

### P0 — remover os bloqueios em ordem de dependência

1. **Escolher um cenário comercial de referência e tornar o ensaio reproduzível**
   - O mantenedor fornece localmente um título que tenha direito de usar, o formato/dump próprio e os dados de sistema necessários. Não enviar jogo, firmware, chave ou save ao Git/CI.
   - Registrar Title ID, região/versão quando identificáveis, formato, requisitos de serviço e resultado por estágio. Usar o mesmo título, build, entrada e orçamento em comparações.

2. **Fechar o caminho de conteúdo**
   - Validar NCSD/NCCH/ExeFS/RomFS/CIA, hashes, regiões, tamanhos, alinhamentos, identidade do título e erros sem travar o frontend.
   - Integrar as primitivas NCCH já criadas ao caminho de boot, criar store em memória de KeyX por slot e parser estrito de SEEDDB fornecida pelo usuário; resolver seed por Title ID e verificar o word 0x114 antes de descriptografar.
   - Tratar boot de conteúdo, instalação CIA, updates, DLC e ROM Bundles como capacidades separadas. Instalação/bundles ficam depois do primeiro boot quando um título em arquivo único for suficiente.

3. **Fechar o kernel e o IPC que os títulos exigirem**
   - Completar SVCs, estados de thread, timeouts, temporizadores, IRQ/GIC e semântica de memória usados pelo cenário.
   - Implementar processos independentes, namespaces de handles e transporte de sessões/handles quando o trace do título depender de servidores/processos separados.
   - Manter testes guest-side do request/reply/receive e de COPY/MOVE de handles, com rollback atômico.

4. **Completar os serviços HLE por evidência**
   - Registrar cada `GetServiceHandle`/comando IPC, ACL do ACI, resposta, evento e interrupção.
   - Priorizar `fs:USER`, `apt:U`, `cfg:u`, `am:*`, `hid:USER`, `gsp::Gpu`, `dsp::DSP` e `csnd:SND` segundo a primeira falha observada do título; não preencher lacunas com respostas neutras sem contrato.

5. **Provar a cadeia de vídeo PICA/GSP**
   - Usar cenas determinísticas próprias e depois o título escolhido para verificar command lists, vertex fetch/shader, rasterização, color/depth target, DMA, cache, DisplayTransfer e scanout das duas telas.
   - Corrigir a tela inferior preta e confirmar a origem guest-driven de cada tela. O presenter host não conta como implementação PICA.

6. **Fazer entrada e áudio chegarem ao jogo**
   - Validar PAD, circle pad e touch na memória HID consumida pelo guest.
   - Rastrear `csnd:SND` e `dsp::DSP` desde inicialização/IPC até buffers de áudio, mixagem, interrupções e saída host; confirmar áudio audível.

   **Lacunas concretas de protocolo (pesquisa 30/11/2026):**
   - CSND `PlaySoundDirectly` (`0x00040080`) consta no contrato público e está ausente do dispatcher Aceris. O comando usa `direct_sound_offset` da shared memory; a estrutura Offset3 ainda precisa de especificação independente ou trace, portanto não implementar por suposição.
   - DSP `SendFifoEx`/`RecvFifoEx`, `GetSemaphore`, `ClearSemaphore`, `MaskSemaphore`, `CheckSemaphoreRequest`, `GetPhysicalAddress`/`GetVirtualAddress` e wrappers de filtro/SPI2 estão ausentes. Implementar primeiro o subconjunto exigido pelo trace do título; preservar respostas de erro para comandos ainda não modelados.
   - `LoadComponent` (`0x001100C2`) **já lê o buffer mapeado do guest** (limite de 4 MiB), valida o cabeçalho `DSP1`, quantidade de segmentos, faixas de origem/destino, tipos de memória, máscaras de bancos e SHA-256, e grava os segmentos selecionados na RAM DSP. A gravação é staged para rejeitar imagens inválidas sem sobrescrever parcialmente a RAM. Ainda não verifica a assinatura RSA do firmware nem executa instruções DSP; o segmento especial de `0x214` bytes é zerado porque a leitura de `CfgS:GetConfigInfoBlk8` ainda não foi integrada. Os testes sintéticos e de IPC não equivalem a validação com firmware de console em hardware.
   - O Cookie Clicker executou `csndInit()`, mas `Sound.init` falhou depois. O trace estático aponta a rota `dsp::DSP`; ainda falta capturar no runtime a primeira chamada/resposta que diverge. Não assumir que `PlaySoundDirectly` ou `LoadComponent`, isoladamente, causou essa falha.

7. **Persistir o progresso do título**
   - Validar save data/extdata/sdmc por operações reais de criação, leitura, escrita, flush, fechamento e reabertura; garantir que o progresso persista após reiniciar o Aceris.

8. **Atingir desempenho de jogo**
   - Medir sessão completa com MMU, serviços e renderização ativos em builds Release; fazer PC x86-64 e Android ARM64 físico com mesma configuração. Não extrapolar resultados de microbenchmarks para FPS de jogos.

### P1 — consolidar compatibilidade e qualidade de uso

1. Ampliar a matriz ARM11/CP15/VFP/Thumb e a temporização após identificar o subconjunto realmente exigido pelos títulos escolhidos.
2. Fechar os recursos PICA avançados e as diferenças de precisão que aparecerem nos testes: GAS/shadow, cubemap/projection, formatos/LOD, tiled layout e sincronização assíncrona.
3. Validar ciclo de vida e periféricos em hardware: Android pause/resume/SAF, gamepads, touch, áudio, orientação e desktop Win/Linux/macOS.
4. Completar instalação de CIA, updates/DLC e biblioteca de conteúdo conforme os formatos que o usuário pretende usar.
5. Melhorar configuração por jogo, remapeamento de controles e diagnóstico somente depois que os controles básicos forem realmente guest-visible.

### P2 — paridade de produto e compatibilidade ampla

9. **Recursos de conveniência**
   - Configurações por jogo, remapeamento de controles, shaders/cache, escalas de resolução, limites de velocidade, screenshots e ferramentas de diagnóstico.
   - Save states somente depois que o estado completo de CPU, GPU, DSP, serviços, timers e armazenamento puder ser serializado com segurança.

10. **Matriz pública de compatibilidade**
    - Selecionar títulos de teste por variedade de subsistemas e registrar versão/região, formato, requisitos de sistema, renderer, configuração, resultado e logs.
    - Usar uma escala interna simples: não inicia, inicia sem imagem, imagem parcial, menu, gameplay, gameplay com áudio, conclusão.
    - Só anunciar um jogo como jogável após sessão reproduzível com entrada, vídeo, áudio e salvamento testados.

## Sequência de execução recomendada

1. Perfil de CPU/GPU no cenário Cookie Clicker, sem mexer em arquivos de outro agente.
2. Diagnóstico da tela preta com cenas PICA200 próprias e captura de cada estágio do pipeline.
3. HID guest-side e primeiro controle real de um homebrew.
4. Scheduler/IPC/serviços que o primeiro título comercial exigir, guiados por traces.
5. Áudio/DSP e save data.
6. Teste de um jogo comercial escolhido pelo mantenedor, com dump próprio e requisitos do sistema fornecidos pelo usuário.
7. Expandir a matriz de jogos e só então priorizar recursos avançados.

## Critério de sucesso do primeiro jogo jogável

Um título comercial só será considerado jogável quando:
- carregar um NCCH/CIA criptografado a partir de dados e material de chave/seed fornecidos pelo usuário, sem procurar ou embutir segredos;
- chegar ao menu e permitir navegação por controles guest-side;
- renderizar corretamente as duas telas durante uma sessão contínua;
- produzir áudio audível sem travamentos relevantes;
- permitir salvar e carregar progresso pelo fluxo normal do jogo;
- manter desempenho suficiente para jogar, sem depender de limites artificiais de quadros;
- passar por uma sessão reproduzível documentada em PC e, posteriormente, Android.

## Referências públicas consultadas

- Azahar — visão geral, plataformas, recursos e requisitos: https://github.com/azahar-emu/azahar
- Azahar — página oficial: https://www.azahar-emu.org/
- Azahar — releases e changelogs públicos (incluindo melhorias de interpreter, Android e configurações por aplicativo): https://github.com/azahar-emu/azahar/releases
- Azahar — lista pública de compatibilidade: https://github.com/azahar-emu/compatibility-list

A lista de compatibilidade do Azahar usa uma escala de 0 a 5 e distingue títulos não testados; ela serve como referência para escolher cenários, não como promessa de compatibilidade do Aceris.

## Regra de implementação

Toda implementação do Aceris permanece 100% original e em Rust, somente na branch `main`. Referências externas orientam o que testar e qual comportamento buscar; não fornecem código para reutilização. Preservar o isolamento de trabalho entre agentes e consultar o mantenedor antes de qualquer sobreposição.


## Revisão de produto — 30/11/2026

A auditoria de recursos publicada do Azahar foi atualizada com a referência estável 2127.1. Consulte [Inventário de funcionalidades do Azahar](AZAHAR_FEATURE_AUDIT_2026-11.md) para a cobertura completa por biblioteca, conteúdo, execução, gráficos, controles, sistema, multiplayer e ferramentas.

A referência estável passou a ser Azahar 2127.1. O inventário correspondente foi atualizado em [AZAHAR_FEATURE_AUDIT_2026-11.md](AZAHAR_FEATURE_AUDIT_2026-11.md). A meta P0 continua sendo um título comercial reproduzível com imagem nas duas telas, entrada, áudio e save data. ADPF, ROM Bundles, save states completos, cheats, multiplayer, 3GX e ferramentas avançadas não substituem esses bloqueios. A Home segue o protótipo do mantenedor e a especificação independente em [UI_REDESIGN.md](UI_REDESIGN.md).


## Atualização de estado — 02/12/2026

No HEAD `0961d944e5bef617f1821dfe04741f3a2cd687eb`, o Aceris avançou em duas frentes de produto:

1. **Configurações da Home:** já existe interface funcional nas categorias Biblioteca, Desempenho, Controles e Personalização. Inclui idioma PT-BR/inglês/espanhol, 12 temas, seis acentos, fundos procedurais, wallpaper local (seletor limitado ao desktop), dim, motion, status bar, hints e quatro fontes. Isso não equivale a configurações completas de sistema, gráficos, áudio ou perfis universais por jogo.
2. **Cheats:** existe parser/serializador e interpretador próprios em `aceris-core::cheats`. O motor ainda não foi conectado ao acesso à memória guest/ciclo de frames, ao Title ID, à persistência e à interface de jogador; a funcionalidade permanece parcial e não deve ser exposta como pronta.

A CI mais recente vinculada ao HEAD concluiu com sucesso. Nenhuma dessas alterações muda a prioridade P0: fazer um jogo comercial de propriedade do mantenedor chegar a uma sessão reproduzível com vídeo nas duas telas, entrada guest-side, áudio audível e save data. O comportamento do Azahar continua sendo alvo funcional, nunca fonte de código/asset/estrutura.
