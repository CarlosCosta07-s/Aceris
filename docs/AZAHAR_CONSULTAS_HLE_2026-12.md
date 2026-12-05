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

- Repositório: https://github.com/hrydgard/ppsspp, revisão 673d7fb772590b6cc1774823bf7cec3a2bf38544 (clone somente leitura; licença GPLv2+, a confirmar no arquivo LICENSE.TXT do clone).
- Uso: apenas a estratégia geral (manter formas de instrução quentes no caminho em cache/IR; cache de blocos). Nenhum código copiado; implementação própria em Rust.
- Resultado medido no Aceris (Cookie Clicker, 400 quadros, release): sem ganho mensurável — ruído de 11,7–16 s entre execuções iguais, tanto com quanto sem a mudança. Fallbacks do cache de blocos A32 seguem ~46% dos lookups; validação é apenas sintética (testes de equivalência contra o interpretador preciso).

## ptm:gets / ptm:play (2026-12-05)

- Fato extraído de Azahar rev 3625aa0 (`src/core/hle/service/ptm/ptm_gets.cpp`, `ptm_play.cpp`): ambos expõem a mesma tabela de comandos de leitura do `ptm:u` (adaptador, concha, bateria, passos). Aceris os atende com o mesmo despachante do `ptm:u`; GetSystemTime (0x0401) e comandos de moedas ainda não implementados. Validação apenas sintética.

## act:u (2026-12-05)

- Fato extraído de Azahar rev 3625aa0 (`src/core/hle/service/act/act.cpp`, `act_u.cpp`): Initialize (0x01) e GetAccountInfo (0x06) respondem sucesso sem escrever no buffer de saída; os demais comandos são nulos. Aceris faz o mesmo; sem conta modelada, o buffer de GetAccountInfo permanece intocado. GetErrorCode (0x02) fica pendente (mapeamento de resultado para código de erro não registrado). Validação apenas sintética.

## nim:u (2026-12-05)

- Fatos extraídos de Azahar rev 3625aa0 (`src/core/hle/service/nim/nim_u.cpp`): Cancel/CommitSystemTitles/FormatSaveData respondem sucesso; GetCustomerSupportCode, IsCommittableAllSystemTitles, IsPendingAutoTitleDownloadTasks e GetNumAutoTitleDownloadTasks devolvem zero/falso; GetProgress devolve registro zerado (13 palavras de resposta); os eventos de fundo para menu e news são entregues como handles. Aceris replica isso; os demais comandos (tarefas, hashes, downloads) seguem não implementados. Os eventos nunca são sinalizados. Validação apenas sintética.
