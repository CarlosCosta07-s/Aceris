# Arquitetura do núcleo único Aceris

**Decisão de arquitetura — 20/12/2026**

O Aceris terá um único estado guest ativo por sessão. O núcleo e o ciclo de vida já existentes no Aceris permanecem como base e proprietários desse estado. As implementações próprias não serão reescritas nem eliminadas para dar lugar ao Azahar-RF.

O Azahar-RF será a referência técnica e uma fonte de componentes novos quando uma lacuna concreta for confirmada. A integração será aditiva: novas partes podem ser implementadas em Rust, C++ ou outra linguagem adequada, com adaptadores explícitos para o núcleo Aceris. Não haverá um segundo `Core::System` executando o mesmo jogo na sessão normal.

## Fonte de referência

- Repositório: [rfandango/azahar-rf](https://github.com/rfandango/azahar-rf)
- Revisão fixada: `c6b535df8e9e157a91fa0f82ff7ab5872749cd73`
- Local: `vendor/azahar-rf`
- Azahar upstream: [azahar-emu/azahar](https://github.com/azahar-emu/azahar)

O submódulo preserva a revisão de referência, o histórico e os avisos originais. A comparação de versões e qualquer portagem devem sempre registrar o SHA upstream, o caminho de origem, o cabeçalho/licença e os testes aplicáveis.

## Proprietário do estado guest

O núcleo Aceris existente permanece responsável pela sessão guest. A regra é não duplicar CPU, RAM, scheduler, memória virtual, GPU ou periféricos na sessão ativa.

| Subsistema | Base ativa no Aceris | Regra de integração |
|---|---|---|
| Boot, sessão e ciclo de vida | `aceris_core::System` | Preservar a sessão atual; não iniciar um segundo executor guest para o mesmo título. |
| ARM11, intérprete e MMU | Implementação Rust existente | Manter o código e incorporar correções comprovadas em módulos ou helpers aditivos. |
| Kernel, processos, threads e SVC | Implementação Rust existente | Completar lacunas específicas sem reescrever o dispatcher ou os contratos atuais. |
| IPC e serviços HLE | Implementação Rust existente | Adicionar comandos/serviços com testes guest-side e sem criar tabelas de estado concorrentes. |
| Loaders, filesystem e saves | Implementação Rust existente | Ampliar formatos e semântica sem quebrar os loaders e dados atuais. |
| PICA200, VSH/GSH, fragmentos e LCD | Implementação Rust existente | Acrescentar recursos PICA faltantes; preservar rasterizador, TEV, codecs e render target existentes. |
| DSP, CSND e áudio | Implementação Rust existente | Completar os caminhos necessários e manter um único relógio/mixer guest. |
| Frontends e UX | Aceris desktop/Android | Continuar usando a mesma API de sessão e os serviços do núcleo Aceris. |

Um componente C++ poderá ser ligado por ABI/FFI quando isso for tecnicamente necessário. A interface deve especificar ownership, alinhamento/layout, concorrência, sincronização, erros, alocação/liberação e ciclo de vida. O componente não pode criar ou manter um segundo estado de console.

## Código Aceris a preservar

Devem permanecer disponíveis e servir de base para a integração: CPU ARM11/Thumb, CP15/MMU/TLB, kernel/SVC/IPC, loaders NCCH/NCSD/ExeFS/RomFS, serviços HLE, fila GSP e command lists, VSH/GSH, pipeline PICA200 de geometria/fragmentos/TEV, texturas e cache, rasterizador de referência, codecs de render target, DSP/CSND, persistência de cheats por Title ID e contratos dos frontends.

A lista não declara suporte completo. Cada subsistema conserva seu código atual e recebe acréscimos isolados conforme as lacunas e a evidência de testes.

## Ponte Azahar existente

O submódulo `vendor/azahar-rf`, o crate `aceris-azahar-bridge` e o alvo `azahar_libretro` continuam disponíveis para sondagem, comparação e validação de integração. O executável `aceris-azahar-probe` é uma ferramenta de diagnóstico separada.

A ponte Libretro carrega um runtime Azahar completo e, portanto, possui seu próprio estado guest. Ela **não** deve ser chamada em paralelo com o `aceris_core::System` em uma sessão de jogo normal. Seu papel atual é diagnóstico/diferencial; ela não constitui a fusão de subsistemas Aceris.

## Processo de integração

1. Identificar uma lacuna observável do Aceris e localizar a implementação ou o comportamento correspondente no commit fixado do Azahar-RF.
2. Verificar dependências, semântica, licença por arquivo e se a funcionalidade pode ser adicionada sem importar um subsistema inteiro.
3. Implementar em módulo novo ou em uma pequena extensão ao contrato existente. Não remover código funcional do Aceris.
4. Adicionar testes unitários e regressões de integração que cubram tanto o novo caminho quanto o comportamento anterior.
5. Executar CI desktop/Android e registrar a validação real; testes pendentes ou cancelados não contam como aprovação.
6. Atualizar `docs/AZAHAR_PROVENANCE.md`, `docs/CAPABILITY_MATRIX.md` e a documentação de compatibilidade envolvida.

## Incremento já registrado

O commit Azahar-RF `1fcb439caad6d51df6940893b5ad76e83f435228` identificou uma lacuna na seleção das unidades PICA de textura realmente lidas por TEV e iluminação. O Aceris recebeu uma implementação Rust independente em `gpu/texture_usage.rs`, integrada a `texture.rs` e `fragment_pipeline.rs`. Ela filtra unidades não referenciadas, conta somente os operandos consumidos por cada operação, inclui seletores de bump/shadow e mantém ProcTex separado. Os testes de regressão estão no próprio módulo GPU.

A detecção de cobertura exata das quatro bordas de grandes malhas, presente no mesmo commit upstream, ainda não foi portada: ela depende de cache de superfícies, análise de liveness e políticas de render pass do renderer acelerado do Azahar. O rasterizador atual do Aceris não tem a mesma estrutura; copiar apenas a condição não seria seguro.

## Critérios para um único núcleo Aceris

- Uma sessão de jogo possui somente um proprietário de estado guest: o `aceris_core::System`.
- Nenhum runtime Azahar completo executa CPU/RAM/GPU guest em paralelo na sessão normal.
- Recursos complementares novos entram nos contratos existentes ou por interfaces modulares estáveis, sem apagar implementações Aceris.
- Os caminhos desktop e Android usam a mesma sessão guest e preservam seus adaptadores de plataforma.
- CI, testes diferenciais, homebrew e títulos de validação são aprovados antes de declarar compatibilidade.

**Estado em 20/12/2026:** o submódulo Azahar-RF está fixado, a ponte de diagnóstico existe e a primeira política PICA complementar foi integrada. A integração completa das lacunas do kernel, serviços, GPU, áudio, desempenho e frontends continua em andamento; os builds desta revisão ainda não foram confirmados como aprovados.
