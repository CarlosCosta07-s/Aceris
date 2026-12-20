# Integração aditiva com Azahar-RF

**Objetivo:** melhorar o núcleo Aceris existente incorporando, em partes isoladas, funcionalidades que ainda faltam e que sejam confirmadas na referência Azahar-RF. O código atual do Aceris deve permanecer; não há autorização para substituir ou reescrever os subsistemas existentes.

## Base e referência

O repositório [rfandango/azahar-rf](https://github.com/rfandango/azahar-rf) está disponível em `vendor/azahar-rf`, fixado em:

`c6b535df8e9e157a91fa0f82ff7ab5872749cd73`

O fork é C++. O Aceris mantém seu núcleo Rust, podendo receber novas implementações em Rust ou componentes nativos C/C++ quando isso for tecnicamente justificável. A linguagem de origem não obriga uma migração global.

## Regras para toda integração

1. **Preservar o código existente.** Não remover nem substituir executores, serviços, renderizadores ou estruturas já implementados só para acomodar um componente novo.
2. **Integrar lacunas concretas.** Cada item deve partir de uma diferença verificável entre os módulos Aceris e Azahar-RF, não de uma importação ampla e especulativa.
3. **Isolar a implementação.** Preferir módulos novos e pequenos pontos de integração; quando for necessário C/C++, usar uma fronteira ABI estável com ownership, ciclo de vida, sincronização, erros e build definidos.
4. **Não duplicar estado guest.** Um componente novo não deve criar um segundo CPU/estado de console para o mesmo jogo. Ele deve complementar um subsistema existente ou substituir uma implementação somente após uma decisão explícita e testes de paridade.
5. **Manter licenças e proveniência.** Verificar o cabeçalho/licença da unidade de origem. Preservar avisos aplicáveis e registrar o commit, os caminhos envolvidos, as modificações e os testes em `docs/AZAHAR_PROVENANCE.md`. Quando a implementação for independente, registrar a referência comportamental e declarar que nenhum código upstream foi copiado.
6. **Validar antes de anunciar.** Testes unitários, integração, CI desktop e Android e, quando necessário, validação em dispositivo real. Uma função compilável não é prova de compatibilidade ampla.

## Integração já existente

O crate `aceris-azahar-bridge` e o alvo `azahar_libretro` estabelecem uma fronteira inicial C++/Rust para sondagem e testes. O executável `aceris-azahar-probe` é uma ferramenta de diagnóstico; não é o caminho normal de execução do jogo. A existência dessa ponte não significa que o runtime esteja unificado ou que todos os subsistemas Aceris tenham sido incorporados ao Azahar.

A execução normal do Aceris mantém o núcleo Rust existente. O submódulo pode ser usado como referência e como origem de componentes adicionais, sem retirar as implementações Aceris já existentes.

## Primeiro incremento registrado nesta revisão

O commit Azahar-RF `1fcb439caad6d51df6940893b5ad76e83f435228` introduziu, entre outras alterações de GPU, uma política que filtra unidades PICA de textura não referenciadas por TEV/iluminação.

A resposta no Aceris está implementada em `crates/aceris-core/src/gpu/texture_usage.rs`, integrada ao pipeline de fragmentos. A implementação é Rust independente: respeita a quantidade de operandos consumidos por cada operação TEV, inclui seletores de bump/shadow, filtra pelas unidades habilitadas e não decodifica descritores de textura não utilizados. Testes de regressão foram adicionados ao módulo de GPU. Consulte `docs/AZAHAR_PROVENANCE.md`.

## Próximos trabalhos

A ordem deve ser decidida por evidência de compatibilidade e dependências do Aceris:

- completar Gas/shadow e outros caminhos PICA ainda marcados como parciais;
- ampliar o conjunto de serviços HLE e SVC somente com comandos observados nos traces dos títulos de teste;
- fechar namespaces de handles, processos e IPC quando a inicialização real exigir múltiplos processos;
- melhorar o caminho de vídeo e o primeiro quadro visível sem comprometer o comportamento guest;
- aplicar otimizações Android/desktop apenas depois de medir o caminho quente no Aceris.

Nenhum recurso deve ser declarado integrado enquanto não passar pelos testes correspondentes.