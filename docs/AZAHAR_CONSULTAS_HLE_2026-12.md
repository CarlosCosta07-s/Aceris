# Consultas ao Azahar — serviços HLE e kernel (dezembro/2026)

Registro de rastreabilidade conforme `docs/REGRAS_PARA_IA.md`. Nenhum código foi
copiado: as consultas serviram para confirmar fatos (IDs de comando, layouts de
estruturas, fórmulas, códigos de resultado). As implementações são próprias, em Rust.

- Repositório: https://github.com/azahar-emu/azahar
- Revisão consultada: `3625aa0046807c877a232e9d61a62941009f1a63` (29/11/2026)
- Licença do repositório: GPL-3.0 (raiz). Os arquivos listados abaixo indicam
  GPLv2-ou-posterior, exceto `soc_u.cpp` (GPLv3-ou-posterior).

| Área no Aceris | Arquivos do Azahar consultados | Fatos extraídos | Estado |
|---|---|---|---|
| `services/cro.rs`, `services/ldr.rs` (ldr:ro) | `src/core/hle/service/ldr_ro/ldr_ro.cpp`, `cro_helper.h`, `cro_helper.cpp` | ordem dos campos do header CRO0, tamanhos de entrada das tabelas, ordem do rebase, fórmulas de relocação (absoluta, relativa), layout dos parâmetros dos comandos 0x01–0x09, códigos de erro | Testes sintéticos. Sem CRO real, sem verificação de CRR, relocações de branch ausentes |
| `nfc:u` (`dispatch_nfc_request`) | `src/core/hle/service/nfc/nfc.cpp`, `nfc_results.h` | IDs dos comandos, formas das respostas, códigos de erro | Teste sintético; faixa de modos 1–3 é suposição |
| `cam:u` (`services/cam.rs`) | `src/core/hle/service/cam/cam.cpp`, `cam_params.h` | IDs de comando, validação de portas, fórmulas de GetMaxBytes/GetMaxLines, códigos de erro | Teste sintético; quadro preto, sem sensor |
| `soc:U` (`dispatch_soc_request`) | `src/core/hle/service/soc/soc_u.cpp` | IDs dos comandos, códigos de resultado de inicialização | Teste sintético; ENETDOWN/EBADF para o modo offline são escolha do Aceris |
| `boss:U`/`boss:P` (`dispatch_boss_request`) | `src/core/hle/service/boss/boss.cpp` | IDs e formas das respostas dos comandos consultados | Teste sintético apenas para comandos sem buffer |
| `ir:rst` (`dispatch_ir_rst_request`) | `src/core/hle/service/ir/ir_rst.cpp` | IDs, GetHandles com memória compartilhada de 0x1000 bytes e evento, Initialize/Shutdown | Teste sintético; sem atualização periódica |
| SVCs restantes, ReplyAndReceive, sombras PICA, APT | arquivos de `kernel/svc.cpp`, `video_core/` e `service/apt/` (consultas anteriores desta sessão) | números de SVC, layouts de registradores de sombra, IDs de comandos APT | Ver commits correspondentes; nenhuma validação em hardware |

## Limites conhecidos desta rodada

- Nenhum jogo comercial foi executado; a validação foi feita com testes
  sintéticos e com o homebrew Cookie Clicker (CIA).
- `ldr:ro` nunca carregou um CRO real; a lógica foi testada só com imagens
  geradas pelos próprios testes.
- Desempenho: o Cookie Clicker roda a ~34 ms por frame de 1M instruções em
  release, ainda fora do tempo real.

## Consulta PPSSPP (otimização de CPU), 2026-12-05

- Repositório: https://github.com/hrydgard/ppsspp, revisão 673d7fb772590b6cc1774823bf7cec3a2bf38544 (clone somente leitura). Licença confirmada em `LICENSE.TXT`: GPL versão 2 ou posterior (mais avisos BSD do PSPSDK).
- Uso: apenas a estratégia geral (manter formas de instrução quentes no caminho em cache/IR; cache de blocos com bom aproveitamento). Nenhum código copiado; implementação própria em Rust.
- Resultados medidos no Aceris (Cookie Clicker, 400 quadros, release, máquina com ruído de vários segundos entre execuções iguais): fallbacks do cache de blocos A32 de ~65,9M (cache de 256 entradas) para ~4,8M após cache de 4096 entradas, BX Rm, VFP e mídia ARMv6; tempo de ~13,5 s para ~9,0 s. Ainda não é tempo real. Validação apenas sintética (testes de equivalência contra o interpretador preciso); nenhum jogo comercial foi usado.

## ptm:gets / ptm:play (2026-12-05)

- Fato extraído de Azahar rev 3625aa0 (`src/core/hle/service/ptm/ptm_gets.cpp`, `ptm_play.cpp`): ambos expõem a mesma tabela de comandos de leitura do `ptm:u` (adaptador, concha, bateria, passos). Aceris os atende com o mesmo despachante do `ptm:u`; GetSystemTime (0x0401) e comandos de moedas ainda não implementados. Validação apenas sintética.

## act:u (2026-12-05)

- Fato extraído de Azahar rev 3625aa0 (`src/core/hle/service/act/act.cpp`, `act_u.cpp`): Initialize (0x01) e GetAccountInfo (0x06) respondem sucesso sem escrever no buffer de saída; os demais comandos são nulos. Aceris faz o mesmo; sem conta modelada, o buffer de GetAccountInfo permanece intocado. GetErrorCode (0x02) fica pendente (mapeamento de resultado para código de erro não registrado). Validação apenas sintética.

## nim:u (2026-12-05)

- Fatos extraídos de Azahar rev 3625aa0 (`src/core/hle/service/nim/nim_u.cpp`): Cancel/CommitSystemTitles/FormatSaveData respondem sucesso; GetCustomerSupportCode, IsCommittableAllSystemTitles, IsPendingAutoTitleDownloadTasks e GetNumAutoTitleDownloadTasks devolvem zero/falso; GetProgress devolve registro zerado (13 palavras de resposta); os eventos de fundo para menu e news são entregues como handles. Aceris replica isso; os demais comandos (tarefas, hashes, downloads) seguem não implementados. Os eventos nunca são sinalizados. Validação apenas sintética.

## Relocações de branch do CRO (2026-12-05)

- Azahar rev 3625aa0 (`ldr_ro/cro_helper.cpp`) lista os tipos ThumbBranch(10), ArmBranch(28), ModifyArmBranch(29) e AlignedRelativeAddress(42), mas deixa-os como `UNIMPLEMENTED()`; portanto não há comportamento a extrair dali.
- Aceris implementa 28 (B/BL ARM, imm24 em palavras, ±32 MiB) e 10 (par BL Thumb, ±4 MiB) a partir da codificação pública das instruções ARM/Thumb; destinos desalinhados ou fora do alcance retornam o erro de formato 0x22 (escolha do Aceris, não observada em hardware). O "clear" desses tipos deixa a instrução intacta. Os tipos 29 e 42 seguem recusados. Validação apenas sintética.

## ir:USER (2026-12-05)

- Fatos extraídos de Azahar rev 3625aa0 (`src/core/hle/service/ir/ir_user.cpp`): cabeçalho de 16 bytes na memória compartilhada (connection_status @8, trying_to_connect_status @9, connected @12, initialized @14); InitializeIrNopShared (0x18) marca `initialized`; RequireConnection (0x06) com dispositivo desconhecido grava connection_status=1 e trying_to_connect_status=2; Disconnect (0x09) zera connection_status e connected; GetReceiveEvent/GetSendEvent/GetConnectionStatusEvent (0x0A–0x0C) entregam eventos; FinalizeIrNop (0x02) libera a memória. Aceris replica isso sem periférico IR (nenhum dispositivo conecta; o caso device_id=1 do Azahar, Circle Pad Pro, não é modelado). Buffers de envio/recepção e SendIrNop seguem não implementados. Validação apenas sintética.

## news:u (2026-12-05)

- Fato extraído de Azahar rev 3625aa0 (`src/core/hle/service/news/news_u.cpp`, `news.cpp`): `news:u` expõe somente AddNotification (0x01), que grava a notificação no banco do sistema. Aceris aceita o comando e descarta a notificação (sem banco de notícias nem tela para exibi-la). Validação apenas sintética.

## act:u GetErrorCode (2026-12-05)

- Fatos extraídos de Azahar rev 3625aa0 (`src/core/hle/service/act/act_errors.h` e `act_errors.cpp`): 246 pares descrição de resultado (módulo 83) -> código exibido (ex.: 101 -> 022-0501); resultados de outros módulos ou descrições ausentes mapeiam para 022-9999. Os números foram transcritos para `services/act.rs` (tabela ordenada, busca binária própria). Validação apenas sintética.

## ptm:gets GetSystemTime (2026-12-05)

- Fato extraído de Azahar rev 3625aa0 (`service/ptm/ptm.cpp`, `kernel/shared_page.cpp`): GetSystemTime (0x0401 em `ptm:gets`) devolve um u64 de milissegundos desde 2000-01-01 (offset de 3 155 673 600 000 ms em relação a 1900). Aceris usa o mesmo relógio da página compartilhada (relógio do host na carga + tempo virtual). O despachante é compartilhado com `ptm:u`/`ptm:play`, então eles também respondem a esse comando. Validação sintética: só confere que o valor é posterior a 2020.

## Governador de desempenho automático (Aceris, 2026-12)

Implementação própria (`crates/aceris-core/src/governor.rs`), sem consulta de código de terceiros.
Substitui o orçamento fixo de 100 000 instruções/quadro: mede ns por instrução (média móvel),
ajusta o orçamento para ocupar 85% do quadro (75/55/40% com térmico leve/moderado/severo; ×0,8 com
economia de bateria), mudanças limitadas a −30%/+25% por quadro, teto de 4 M instruções e piso de 50 k.
Quadro com guest ocioso não reduz o orçamento e o frontend dorme o resto do quadro (a CPU do host descansa).

- Desktop: ligado ao loop de jogo; `ACERIS_FRAME_BUDGET` continua como fixação para depuração;
  bateria/AC lida de `/sys/class/power_supply` (Linux).
- Android: `aceris_system_set_host_hints(thermal 0–3, battery_saver)` e
  `aceris_system_run_governed_frame(&sleep_ns)`; a ponte Kotlin/Java ainda precisa chamar
  `PowerManager` (thermal status) — não testado em dispositivo.
- Validação: testes unitários sintéticos (convergência, limites, térmico, ociosidade). Não há medição
  de bateria/temperatura reais nem de jogos comerciais. Frameskip e escala de resolução automáticos
  ainda não existem.

## GetSystemTick contínuo (2026-12-08)

Consulta: Azahar rev 3625aa0046807c877a232e9d61a62941009f1a63 (`src/core/hle/kernel/svc.cpp`,
`src/core/core_timing.cpp`, GPLv2+) — apenas o fato de que `GetSystemTick` devolve os ticks do timer
do núcleo, que avançam continuamente com a execução, e não só a cada fim de fatia. Sem cópia de código.

Implementação própria: `session.rs` soma ao tempo virtual as instruções já executadas no lote atual
(`unaccounted_instructions` + `current_call_executed`), limitadas ao fim da fatia (`tick_ceiling_ns`).
Efeito medido (Cookie Clicker, 1500 quadros, headless): mesmo pc final que antes, e passa a haver
áudio drenado; loops de espera com `GetSystemTick` deixam de ver o mesmo valor repetido.
Limite: carregamento continua lento (limitado pela velocidade do interpretador); ainda sem listas de GPU.

## Dicas térmicas/bateria no Android e PC (2026-12-08)

Implementação própria, sem consulta de código de terceiros: `governor::host_hints_from_sysfs` lê
`/sys/class/thermal/thermal_zone*/temp` e `/sys/class/power_supply/*` (bateria: `temp` em décimos de
°C, `status`, `capacity`). PC e Android usam a mesma função; o Android a relê a cada 300 quadros.
Limite: apps Android costumam ser barrados nesses arquivos — nesse caso as dicas ficam em "normal"
(não há o status térmico oficial via `PowerManager`; isso exigiria JNI e não foi feito). Validado
apenas com árvore sysfs sintética em teste unitário; sem medição em dispositivo real.

### Avanço rápido de espera ocupada (2026-12-08)

Heurística própria (sem código de terceiros): mais de 16 chamadas seguidas a GetSystemTick, com menos de 4096
instruções entre elas, fazem o relógio virtual saltar 4096 ticks por chamada, sempre limitado ao fim da fatia e
sem nunca regredir. Evita gastar interpretador numa espera que só depende do tempo. Validação: 2051 testes do
núcleo passam; Cookie Clicker em 400 quadros fez 315 SendSyncRequest (SVC 0x32) contra 179 leituras ROMFS da
medição anterior, que não é a mesma métrica — não é prova de ganho. Ainda sem listas de GPU em 700 quadros.
