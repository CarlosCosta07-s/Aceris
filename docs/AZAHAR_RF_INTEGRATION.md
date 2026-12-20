# Integração por etapas com Azahar-RF

**Objetivo:** completar o único núcleo Aceris-Core com componentes que já estejam prontos no Azahar RF, preservando o código Aceris existente. O projeto continua independente; Azahar RF é uma fonte upstream de componentes e referência de comportamento, não uma base para substituir o Aceris.

## Base fixada

- Repositório: [rfandango/azahar-rf](https://github.com/rfandango/azahar-rf)
- Submódulo: `vendor/azahar-rf`
- Revisão auditada: `c6b535df8e9e157a91fa0f82ff7ab5872749cd73`

A análise de uma nova funcionalidade deve identificar a revisão exata e os arquivos correspondentes. Não usar o estado móvel de uma branch como fonte reprodutível.

## Processo obrigatório em duas fases

### Fase 1 — Extração e inventário

Antes de conectar qualquer componente ao runtime:

1. Confirmar que a função existe e está concluída na revisão upstream selecionada.
2. Confirmar que a função ainda falta no Aceris; consultar o código e `docs/AZAHAR_PROVENANCE.md` para não duplicar trabalho já realizado.
3. Registrar arquivo, caminho, commit, hash do arquivo, cabeçalho/licença, dependências e testes relevantes.
4. Manter cada unidade aprovada isolada do runtime Aceris nesta fase. Não adaptar a lógica nem alterar contratos existentes para fazê-la compilar antes da fase de unificação.
5. Não classificar stubs, declarações sem handler ou código parcial como componentes prontos.

### Fase 2 — Unificação

Somente depois de concluir o inventário e a extração aplicável:

1. Conectar os componentes selecionados por adaptadores claros às estruturas Aceris existentes.
2. Preservar o código Aceris; não reescrever CPU, MMU, kernel, serviços, PICA, rasterizador, áudio ou ciclo de vida apenas para acomodar a origem upstream.
3. Manter um único proprietário do estado guest por sessão. Um runtime Azahar completo não pode executar em paralelo com `aceris_core::System` na sessão normal.
4. Testar entradas, saídas, efeitos colaterais e erros com testes unitários e de integração.
5. Atualizar a matriz de capacidades e o ledger de proveniência apenas após validar o comportamento.

A lista de candidatos e o estado da primeira auditoria estão em [AZAHAR_RF_EXTRACTION_AUDIT.md](AZAHAR_RF_EXTRACTION_AUDIT.md).

## Código Aceris já existente

O núcleo Rust atual continua sendo a base de boot, sessão, CPU, memória, kernel, IPC, loaders, serviços HLE, PICA200, rasterização software, DSP/CSND e frontends. Os arquivos existentes não devem ser substituídos por equivalentes maiores de Azahar apenas porque estão disponíveis upstream.

O Aceris já contém implementações com comportamento derivado de Azahar, registradas em `docs/AZAHAR_PROVENANCE.md`. Cada nova auditoria precisa conferir esse ledger antes de selecionar código.

## Ponte de diagnóstico

O crate `aceris-azahar-bridge`, o alvo `azahar_libretro` e o executável `aceris-azahar-probe` continuam separados do caminho normal de execução. A ponte pode auxiliar a comparação, mas não é a arquitetura do núcleo unificado.

## Licenciamento e proveniência

A licença deve ser verificada por arquivo, não inferida somente pela licença da raiz. Preservar cabeçalhos, avisos de copyright e os textos de licença aplicáveis. Registrar origem, commit, caminho, hash, natureza da alteração e testes em `docs/AZAHAR_PROVENANCE.md`. A presença de um arquivo no repositório não prova que suas dependências ou sua semântica possam ser incorporadas sem revisão.

## Critérios para considerar a unificação pronta

- Uma sessão possui apenas um proprietário do estado guest: `aceris_core::System`.
- Nenhuma implementação atual do Aceris foi silenciosamente removida ou substituída.
- Cada componente importado tem origem, licença e dependências documentadas.
- Não há comandos que retornem sucesso fictício para operações ainda não implementadas.
- CI desktop/Android, testes diferenciais e testes guest-side passam; validação em hardware é registrada separadamente.

**Estado atual:** há código Aceris extenso, submódulo Azahar RF fixado, ponte diagnóstica e funções derivadas de upstream já registradas. A fase de extração está em andamento; a unificação dos candidatos desta auditoria ainda não foi iniciada.
