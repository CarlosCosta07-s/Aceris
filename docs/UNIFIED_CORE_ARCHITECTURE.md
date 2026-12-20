# Arquitetura do núcleo único Aceris

**Decisão de arquitetura — 20/12/2026**

O Aceris terá um único núcleo ativo por sessão: **Aceris-Core**. Seu código atual e seu ciclo de vida permanecem como base e proprietários do estado guest. O projeto não é um fork nem uma reidentificação do Azahar ou do Azahar RF.

Azahar RF é uma fonte de componentes complementares que ainda faltem ao Aceris. A adoção deve seguir duas fases distintas: primeiro inventariar e isolar componentes prontos; somente depois conectá-los ao núcleo existente. A revisão inicial está em [docs/AZAHAR_RF_EXTRACTION_AUDIT.md](AZAHAR_RF_EXTRACTION_AUDIT.md).

## Fonte de referência

- Repositório: [rfandango/azahar-rf](https://github.com/rfandango/azahar-rf)
- Revisão fixada: `c6b535df8e9e157a91fa0f82ff7ab5872749cd73`
- Local: `vendor/azahar-rf`
- Azahar upstream: [azahar-emu/azahar](https://github.com/azahar-emu/azahar)

Toda comparação deve usar uma revisão fixa e registrar caminho, hash do arquivo, cabeçalho/licença e dependências. Não assumir que o conteúdo atual da branch upstream corresponde ao submódulo fixado.

## Proprietário do estado guest

O núcleo Aceris existente permanece responsável pela sessão guest. Não duplicar CPU, RAM, scheduler, memória virtual, GPU ou periféricos na sessão ativa.

| Subsistema | Base ativa no Aceris | Regra de integração |
|---|---|---|
| Boot, sessão e ciclo de vida | `aceris_core::System` | Preservar a sessão atual; nenhum segundo executor guest para o mesmo título. |
| ARM11, intérprete e MMU | Implementação Rust existente | Preservar o código e completar lacunas verificadas. |
| Kernel, processos, threads e SVC | Implementação Rust existente | Complementar funções específicas sem substituir os contratos atuais. |
| IPC e serviços HLE | Implementação Rust existente | Adicionar handlers ausentes, preservando tabelas e estado já existentes. |
| Loaders, filesystem e saves | Implementação Rust existente | Ampliar sem quebrar loaders e dados atuais. |
| PICA200, VSH/GSH, fragmentos e LCD | Implementação Rust existente | Adicionar funções faltantes sem criar um segundo estado de GPU. |
| DSP, CSND e áudio | Implementação Rust existente | Completar os caminhos ausentes mantendo um único relógio e mixer guest. |
| Frontends e UX | Aceris desktop/Android | Continuar usando a mesma API de sessão e os serviços Aceris. |

Componentes escritos em C++ ou em outra linguagem podem fazer parte do mesmo núcleo quando a análise técnica justificar essa fronteira. Isso não autoriza manter um segundo estado de console ou executar dois runtimes para o mesmo jogo.

## Código Aceris a preservar

Devem permanecer como base: CPU ARM11/Thumb, CP15/MMU/TLB, kernel/SVC/IPC, loaders NCCH/NCSD/ExeFS/RomFS, serviços HLE, fila GSP e command lists, VSH/GSH, pipeline PICA200, texturas e cache, rasterizador de referência, codecs de render target, DSP/CSND, persistência de cheats por Title ID e contratos dos frontends.

Essa lista descreve código existente, não declara suporte completo. A matriz de capacidades é a fonte do estado funcional observado.

## Ponte Azahar existente

O submódulo `vendor/azahar-rf`, o crate `aceris-azahar-bridge` e o alvo `azahar_libretro` continuam disponíveis para sondagem, comparação e validação. O executável `aceris-azahar-probe` é uma ferramenta de diagnóstico separada.

A ponte Libretro carrega um runtime Azahar completo e possui seu próprio estado guest. Ela não deve ser chamada em paralelo com `aceris_core::System` em uma sessão de jogo normal. A ponte não substitui a extração modular nem representa a arquitetura final do Aceris-Core.

## Processo de trabalho em duas fases

### Fase 1 — Extração

- Comparar subsistema por subsistema na revisão fixa de Azahar RF.
- Identificar somente funções completas e ausentes no Aceris.
- Consultar o ledger de proveniência para evitar duplicação.
- Registrar arquivos, hashes, licenças, dependências e testes.
- Manter unidades selecionadas isoladas e sem adaptação de lógica nesta fase.
- Não importar stubs, handlers vazios ou implementações incompletas como se fossem recursos prontos.

### Fase 2 — Unificação

- Conectar somente os componentes identificados na fase anterior.
- Fazer a adaptação nas fronteiras e adaptadores, preservando tanto quanto possível a unidade upstream e sem reescrever o núcleo Aceris existente.
- Resolver ownership, layout, concorrência, sincronização, erros, alocação e ciclo de vida de qualquer fronteira entre linguagens.
- Manter um único estado guest em `aceris_core::System`.
- Adicionar testes diferenciais, regressões e validação de host.
- Atualizar `docs/AZAHAR_PROVENANCE.md`, `docs/CAPABILITY_MATRIX.md` e a documentação de compatibilidade.

## Incremento histórico já registrado

O commit Azahar-RF `1fcb439caad6d51df6940893b5ad76e83f435228` identificou uma lacuna na seleção das unidades PICA de textura lidas por TEV e iluminação. O Aceris recebeu uma implementação Rust independente em `gpu/texture_usage.rs`, integrada a `texture.rs` e `fragment_pipeline.rs`. Esse trabalho anterior permanece documentado no ledger; não é uma nova extração literal nem deve ser contado novamente como lacuna aberta.

## Critérios para um único núcleo Aceris

- Uma sessão de jogo possui somente um proprietário de estado guest: `aceris_core::System`.
- Nenhum runtime Azahar completo executa CPU/RAM/GPU guest em paralelo na sessão normal.
- O código original Aceris permanece preservado.
- Cada componente upstream possui origem, licença, dependências e testes registrados.
- CI, testes diferenciais e homebrew de validação passam antes de anunciar compatibilidade; validação em dispositivo real é registrada separadamente.

**Estado em 20/12/2026:** submódulo Azahar-RF fixado e ponte de diagnóstico presentes. A fase de inventário e extração está em andamento; os candidatos descritos na auditoria ainda não foram unificados.
