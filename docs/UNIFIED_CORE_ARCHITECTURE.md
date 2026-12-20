# Arquitetura do núcleo único Aceris

**Decisão de arquitetura — 20/12/2026**

O Aceris terá um único núcleo de emulação em execução. A base técnica será o código C++ do Azahar-RF, que já incorpora o núcleo Azahar e suas alterações próprias. O código original do Aceris será incorporado ao mesmo núcleo por portagem/adaptação de componentes úteis, não executado como um segundo emulador paralelo.

## Fonte canônica

- Base: [rfandango/azahar-rf](https://github.com/rfandango/azahar-rf)
- Revisão fixada: `c6b535df8e9e157a91fa0f82ff7ab5872749cd73`
- Local no workspace: `vendor/azahar-rf`
- Azahar upstream: [azahar-emu/azahar](https://github.com/azahar-emu/azahar)

O fork é a fonte canônica porque contém o código do núcleo Azahar e acrescenta alterações de plataforma/driver. A comparação consultada em 20/12/2026 entre `master` e `experimental` indica 229 commits exclusivos de `experimental` e 7 commits exclusivos de `master`. Não vamos importar uma segunda cópia inteira do Azahar por cima do fork: isso duplicaria subsistemas e tornaria indefinido qual implementação é a referência.

O submódulo mantém a revisão e a proveniência do fonte. Um clone de trabalho deve inicializá-lo com `git submodule update --init --recursive`. O conteúdo C++ permanece na linguagem original; não há conversão global para Rust.

## Proprietário único do estado de emulação

O runtime final deverá ter um único proprietário para cada estado guest:

| Estado / subsistema | Implementação canônica no runtime | Regra para o Aceris próprio |
|---|---|---|
| Sessão, boot e ciclo de vida | `Core::System` (`src/core/core.*`) | Não manter outro loop ARM11 concorrente. |
| ARM11, intérprete, JIT e sincronização | `src/core/arm`, `src/core/core.*` | Portar correções comprovadas e testes; não executar dois CPUs para o mesmo processo guest. |
| Kernel, processos, threads, memória virtual e SVC | `src/core/hle/kernel`, `src/core/memory` | Comparar handlers e regras Aceris; incorporar somente os casos ausentes/corretos. |
| Loaders NCCH/NCSD/CCI/CIA/3DSX/ELF | `src/core/loader`, `src/core/file_sys` | Preservar descobertas e regressões de loaders próprios como testes de compatibilidade. |
| IPC e serviços HLE | `src/core/hle/service` | Portar serviços Aceris ausentes e testes guest-authored para os módulos Azahar correspondentes. |
| PICA200, geometry, rasterização e LCD | `src/video_core` | Comparar os caminhos Aceris VSH/GSH, fragmentos, TEV e render target; portar apenas melhorias verificadas. |
| DSP, CSND, mixer e saída de áudio | `src/audio_core` | Portar correções e modelos de áudio Aceris que preencham lacunas reais; não manter dois relógios/mixers guest. |
| Saves, save states, cheats e configuração | Kernel/serviços Azahar + adaptadores Aceris | Preservar formatos e UX Aceris por adaptadores no mesmo runtime, evitando duplicar memória/processo. |

## Recursos próprios que não devem ser descartados

Os seguintes trabalhos Aceris continuam valiosos e precisam ser avaliados individualmente durante a migração: regressões guest-authored ARM11/SVC/IPC/GSP, parser de command lists PICA, captura de entradas VSH, execução VSH/GSH, pipeline fragment/TEV, renderização CPU de referência, cache de texturas, DSP/CSND, persistência de cheats por Title ID, identidade do jogo, preferências de layout, atalhos e mapeamento de controles.

A tabela não afirma que tudo isso já foi portado. Cada item precisa de comparação de semântica, testes e registro no ledger de proveniência. Onde Azahar já tem uma implementação mais completa, ela será a implementação ativa; o código Aceris só será transplantado quando adicionar correção, cobertura, desempenho ou uma função não existente.

## Regra de integração

1. Um subsistema guest tem uma única implementação ativa e um único estado.
2. Aceris e Azahar só podem ter estruturas paralelas temporárias em testes diferenciais, nunca em uma sessão de jogo normal.
3. Cada transposição fixa o SHA upstream, verifica o cabeçalho/licença do arquivo, mantém avisos de copyright e atualiza `docs/AZAHAR_PROVENANCE.md`.
4. Testes Aceris que descrevem comportamentos guest tornam-se testes de regressão para o runtime unificado.
5. A ponte Libretro adicionada inicialmente é uma fronteira transitória de host/teste. Ela não representa a conclusão da fusão nem autoriza alternar entre dois emuladores como arquitetura final.
6. A seleção de uma implementação não é por preferência de marca: comparação correta, testes reproduzíveis e fidelidade guest determinam qual código é mantido.

## Etapas de consolidação

### Fase A — inventário e integração do build
Fixar uma única fonte Azahar-RF, auditar CMake/submódulos/dependências/licenças e compilar os targets necessários. O build atual de validação usa o alvo Libretro com renderer de software; ele prova apenas a fronteira de integração quando os workflows terminarem.

### Fase B — runtime único
Fazer o frontend Aceris falar com uma sessão `Core::System` do Azahar-RF. A sessão de jogo deixa de executar `aceris_core::System` Rust em paralelo. Desktop e Android continuam sendo frontends do produto e não devem implementar estado guest.

### Fase C — transplantar diferenciais Aceris
Migrar serviços, regras PICA, correções ARM11, áudio, cheats e persistência por subsistema. Cada migração deve remover a duplicação ativa e adicionar testes à suíte unificada.

### Fase D — GPU e áudio de produto
Substituir o readback/callback de diagnóstico pelo caminho de apresentação acelerada apropriado para desktop e Android. Integrar áudio e controles ao mixer e às entradas do frontend Aceris. O renderer de software permanece fallback de compatibilidade.

### Fase E — limpeza
Depois de paridade de testes e validação em hardware, retirar do caminho ativo os executores Rust substituídos. Não apagar o histórico de decisões nem as regressões que foram portadas.

## Critérios para declarar um único núcleo concluído

- Existe apenas uma instância de `Core::System` e nenhum `aceris_core::System` executa instruções guest na sessão ativa.
- O ciclo único é responsável por CPU, scheduler, MMU, processos, memória, IPC, serviços, PICA, DSP e saves.
- Os recursos exclusivos Aceris aprovados estão dentro desse mesmo ciclo ou ligados como serviços host sem estado guest duplicado.
- Desktop e Android usam a mesma API de sessão, com backends de janela/GPU/áudio específicos por plataforma.
- Builds desktop e Android, testes diferenciais e homebrew/jogos de validação são aprovados antes de anunciar compatibilidade.

**Estado honesto em 20/12/2026:** a fonte Azahar-RF está fixada e existe uma ponte inicial de prova. O runtime unificado, o port das implementações próprias e a validação C++ completa ainda não estão concluídos.
