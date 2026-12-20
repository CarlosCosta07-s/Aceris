# Manifesto de extração — backend Dynarmic A32

**Data da auditoria:** 20/12/2026  
**Destino:** `aceris-core`  
**Branch de referência Aceris:** `main`  
**Azahar RF:** `rfandango/azahar-rf`, commit `c6b535df8e9e157a91fa0f82ff7ab5872749cd73`  
**Submódulo Dynarmic:** `rfandango/dynarmic`, commit `957e9563b7e17bf102c92f1cd8a6fa45d0d542d6`

## 1. Objetivo e decisão

Este manifesto delimita o componente de aceleração ARM A32 que merece ser extraído/avaliado para Aceris-Core. O backend atual do Aceris permanece como executor de referência e fallback. Dynarmic não deve assumir o estado do console nem iniciar um segundo runtime.

A unidade é formada por duas partes distintas:

1. **Motor Dynarmic:** biblioteca de tradução dinâmica A32 para o código nativo do host. É um submódulo independente com sua própria licença e dependências.
2. **Adaptador Azahar RF:** camada C++ que conecta Dynarmic ao modelo de memória, CP15, exclusivas, interrupções, SVC, temporização, processos e save states do Azahar.

O motor pode ser usado sem transformar Aceris em fork do Azahar. O adaptador, porém, está acoplado às classes internas Azahar e não pode ser compilado como um arquivo isolado no núcleo Rust.

## 2. Revisões e proveniência fixadas

| Componente | Revisão | Fonte |
|---|---|---|
| Azahar RF | `c6b535df8e9e157a91fa0f82ff7ab5872749cd73` | https://github.com/rfandango/azahar-rf/tree/c6b535df8e9e157a91fa0f82ff7ab5872749cd73 |
| Dynarmic (submódulo em RF) | `957e9563b7e17bf102c92f1cd8a6fa45d0d542d6` | https://github.com/rfandango/dynarmic/tree/957e9563b7e17bf102c92f1cd8a6fa45d0d542d6 |
| Licença Dynarmic | `LICENSE.txt` no commit acima | https://github.com/rfandango/dynarmic/blob/957e9563b7e17bf102c92f1cd8a6fa45d0d542d6/LICENSE.txt |
| CMake de Dynarmic | `CMakeLists.txt` e `src/dynarmic/CMakeLists.txt` no mesmo commit | https://github.com/rfandango/dynarmic/tree/957e9563b7e17bf102c92f1cd8a6fa45d0d542d6 |

O hash exato foi obtido do gitlink `externals/dynarmic` da árvore RF, não inferido de uma branch móvel.

## 3. Arquivos do adaptador Azahar RF

Arquivos na revisão fixada:

| Arquivo | Responsabilidade identificada | Dependência principal |
|---|---|---|
| `src/core/arm/dynarmic/arm_dynarmic.cpp` | Implementação do adaptador A32, criação/execução do JIT, callbacks, acesso à memória e sincronização de estado. | `Core::System`, `MemorySystem`, Kernel, SVC, VM manager, CoreTiming e classes Dynarmic. |
| `src/core/arm/dynarmic/arm_dynarmic.h` | Interface da instância Dynarmic para o executor ARM do upstream. | `ARM_Interface`, tipos de estado e API A32 do Dynarmic. |
| `src/core/arm/dynarmic/arm_dynarmic_cp15.cpp` | Tradução das operações de coprocessador CP15 para callbacks do modelo Azahar. | Estado CP15 e API de coprocessador A32. |
| `src/core/arm/dynarmic/arm_dynarmic_cp15.h` | Declaração do adaptador CP15. | Interface Dynarmic A32. |
| `src/core/arm/dynarmic/arm_exclusive_monitor.cpp` | Operações load-exclusive/store-exclusive compartilhadas entre núcleos. | Memória e exclusive monitor de Azahar. |
| `src/core/arm/dynarmic/arm_exclusive_monitor.h` | Contrato do monitor de acesso exclusivo. | `ExclusiveMonitor` e API Dynarmic. |
| `src/core/arm/dynarmic/arm_tick_counts.cpp` | Custos/contagem de ciclos por instrução ARM/Thumb. | Regras de timing ARM do upstream. |
| `src/core/arm/dynarmic/arm_tick_counts.h` | Declaração da contagem de ticks. | Tipos comuns upstream. |
| `src/core/arm/dynarmic/jit_code_cache.cpp` | Persistência/reuso do código recompilado por programa/localização. | Sistema de arquivos, hash, metadados de build e estado de cache upstream. |
| `src/core/arm/dynarmic/jit_code_cache.h` | Contrato do cache de blocos nativos. | Tipos internos do núcleo Azahar. |
| `src/core/arm/dynarmic/ahead_translation.cpp` | Tradução antecipada de código, usada pelo caminho experimental de run-ahead. | Dynarmic, memória, cache e estado de run-ahead. |
| `src/core/arm/dynarmic/ahead_translation.h` | Contrato de tradução antecipada. | Tipos de memória e runtime upstream. |
| `src/core/arm/arm_interface.h` | Abstração do executor ARM que o adaptador implementa. | `CoreTiming`, memória, estado de thread e run-ahead. |
| `src/core/arm/exclusive_monitor.h` | Interface comum do monitor exclusivo. | Tipos e memória internos de Azahar. |
| `src/core/arm/exception_handler.h` e implementação | Tratamento de exceções de memória/sinais no host, quando aplicável. | SO host, memória virtual e runtime. |

**Recorte recomendado:** a primeira unidade de estudo é o adaptador A32, CP15, exclusive monitor e tick counts. O ahead translation e o cache persistente de JIT são complementos opcionais; não devem bloquear o primeiro backend funcional.

## 4. Dependências nativas do motor Dynarmic

O CMake do commit fixado informa C++20 e os seguintes requisitos:

| Dependência | Condição / finalidade |
|---|---|
| Boost >= 1.57 | Dependência exigida pelo CMake do Dynarmic. |
| fmt >= 9 | Formatação e diagnósticos. |
| mcl = 0.1.14 | Biblioteca matemática/baixo nível usada pelo motor. |
| tsl-robin-map | Estruturas hash usadas no motor. |
| Oaknut >= 2.0.1 | Emissão de código AArch64 no host ARM64, incluindo Android arm64-v8a. |
| Xbyak >= 7 | Emissão x86-64 no host x86-64. |
| Zydis >= 4 | Backend/decodificação x86-64 no host x86-64. |
| biscuit | Só quando backend RISC-V host é habilitado; não é necessário para alvos Aceris atuais. |
| Catch2 / Unicorn | Apenas opções de testes/fuzzing; não são dependências do runtime normal. |

### Submódulos internos fixados pelo Dynarmic

A árvore do Dynarmic contém os seguintes gitlinks na revisão auditada:

| Submódulo | Commit fixado | Uso principal |
|---|---|---|
| biscuit | `8bd0f7538b9ed7bedf90e789ffbd9eaeb484b28d` | Backend RISC-V host. |
| catch | `76f70b1403dbc0781216f49e20e45b71f7eccdd8` | Testes. |
| fmt | `7b273fbb541c7c9058800bc613f4291274b2d26d` | Formatação. |
| mcl | `5fc4beaf331037649b10625736b41365defb4f50` | Primitivas internas. |
| oaknut | `94c726ce0338b054eb8cb5ea91de8fe6c19f4392` | Emissão AArch64. |
| robin-map | `054ec5ad67440fcd65e0497e5a27ef31f53fcc7f` | Hash map. |
| xbyak | `8c0098b69f95d02dea47efcdd42ab5aa2d03c72d` | Emissão x86-64. |
| zycore | `0b2432ced0884fd152b471d97ecf0258ff4d859f` | Base de Zydis. |
| zydis | `bffbb610cfea643b98e87658b9058382f7522807` | Decodificação x86-64. |

Para Android ARM64, a cadeia mínima presumida pelo CMake é Boost + fmt + mcl + robin-map + Oaknut. Para desktop x86-64, o backend selecionado também requer Xbyak e Zydis. Essa seleção precisa ser validada com a configuração efetiva do CMake no CI do Aceris.

## 5. Licenças e avisos

- O arquivo `LICENSE.txt` do Dynarmic, na revisão fixada, contém licença permissiva estilo zlib/BSD de autoria de merryhime. Não é a licença GPL do adaptador Azahar.
- Os arquivos do adaptador Azahar RF consultados têm cabeçalhos GPL-2.0-or-later.
- Os submódulos transitivos têm licenças próprias e precisam de uma auditoria individual antes de distribuição.
- Qualquer código importado precisa manter os avisos de copyright e licença originais e constar no ledger `docs/AZAHAR_PROVENANCE.md`.

A licença permissiva do motor não remove a licença aplicável ao código do adaptador que venha a ser usado.

## 6. Compatibilidade com a arquitetura atual do Aceris

A análise do código atual mostra:

1. `System` coordena frames, tempo virtual, GPU e serviços; a CPU executada é a sessão `Arm11ProcessSession`.
2. `Arm11ProcessSession` mantém um `Arm11ThreadScheduler` com **um contexto `Arm11Core` por thread guest**, além de contexto principal guardado quando não há thread executável.
3. O caminho quente é `Arm11ProcessSession::run_fast_chunk`, que obtém o contexto da thread atual e executa `Arm11Core::run_fast(&mut address_space, budget)`.
4. O caminho lento usa `step` e o dispatcher SVC; interrupções, eventos e trocas de thread pertencem à sessão/kernel.
5. `Arm11Core` possui estado arquitetural que inclui registradores gerais, CPSR, bancos de registradores/SPSR, CP15, MMU/TLB, VFP, reservas exclusivas e estados WFI/WFE.
6. O save state da sessão serializa contextos por thread e estado arquitetural; o cache de blocos host é reconstruído.

### Consequências para o backend

- O JIT tem de executar o contexto da thread guest selecionada, e devolver o estado arquitetural antes de uma troca de thread, SVC, interrupção, exceção ou operação de save state.
- O callback de memória deve respeitar o `Arm11CodeAddressSpace` e suas permissões, traduções, cache e efeitos colaterais. Não se pode contornar o `Bus` com um ponteiro de memória sem validar o modelo de backing e MMU.
- O adaptador precisa mapear as operações CP15 efetivamente usadas pelo Aceris, não apenas fornecer callbacks que retornam sucesso.
- Operações LDREX/STREX devem compartilhar o sistema de reservas e invalidação do Aceris.
- O contador de ciclos do Dynarmic precisa alimentar o orçamento/time slice do scheduler sem avançar além de deadlines de eventos; o Aceris atualmente cobra tempo virtual a partir da quantidade de instruções executadas.
- O tratamento de SVC precisa preservar o ciclo existente: parar o JIT, retornar o código SVC ao dispatcher HLE, executar a chamada e retomar o mesmo contexto atualizado.
- Os estados de exceção, IRQ/FIQ, WFI/WFE e retorno de exceção devem ser observáveis no mesmo contrato de saída usado pelo scheduler.

**Não é seguro** inserir o objeto `ARM_Dynarmic` de Azahar diretamente no campo `System.cpu`: esse campo não é o proprietário efetivo de todos os contextos guest nem do scheduler.

## 7. Compatibilidade do build do Aceris

O workspace atual é dirigido por Cargo e não possui um CMakeLists de raiz. O build Android usa Rust/Cargo com `cargo-ndk`; o `build.rs` de Android atual só aplica o linker flag `--no-undefined`.

O script `tools/build-azahar-rf-libretro.sh` compila o projeto RF completo como biblioteca Libretro para o bridge de diagnóstico. O crate `aceris-azahar-bridge` usa `libloading` e a API C do Libretro; ele não expõe a classe C++ Dynarmic nem o estado da CPU guest. Portanto, **esse bridge não é o ponto de integração do JIT**.

Uma integração nativa exigirá uma estratégia de build C++ para o motor e uma ABI C pequena e estável entre Rust e C++, ou um wrapper equivalente. O runtime Aceris não pode depender de tipos C++ internos do Azahar. Essa infraestrutura ainda não está presente no workspace.

## 8. Plano de validação antes de ativar o JIT

1. Testar snapshots de registradores/CPSR/SPSR/CP15/VFP entre executor Rust e backend JIT, antes e depois de cada sequência.
2. Comparar acessos alinhados/desalinhados, MMU ligada/desligada, permissões, TLB, page crossing e faults.
3. Validar LDREX/STREX e invalidação por escrita de outros núcleos/dispositivos.
4. Testar cada família SVC com parada/retomada do JIT e manter semântica do dispatcher.
5. Validar exceções, IRQ/FIQ, WFI/WFE, troca de thread, sleep/wakeup e timeouts.
6. Salvar/restaurar estado no meio de um bloco recompilado e validar que o cache nativo pode ser descartado e recomposto.
7. Rodar o mesmo corpus de instruções e homebrew no executor atual e no JIT; divergência de estado é falha bloqueadora.
8. Medir instruções por segundo e tempo de frame em desktop x86-64 e Android ARM64, com os mesmos budgets e configurações.

## 9. Estado da extração

| Unidade | Estado |
|---|---|
| Revisão Dynarmic e licença raiz | Conferidas |
| Dependências e submódulos do motor | Inventariados |
| Arquivos do adaptador RF | Inventariados |
| Contrato de memória/CP15/exclusivas/timing | Lacunas de integração delimitadas |
| Compatibilidade com scheduler por thread e save state | Lacunas de integração delimitadas |
| Build C++ nativo dentro do workspace Aceris | Ainda inexistente |
| Código executável importado/ligado | Não nesta fase |

**Decisão:** Dynarmic é um componente de aceleração elegível e de alta prioridade, mas sua extração não termina com copiar `arm_dynarmic.cpp`. O pacote real inclui o motor, sua cadeia nativa, o adaptador de hardware e contratos de memória/scheduler. A fase atual documenta a cadeia e impede uma integração incompleta que abandone o comportamento do Aceris.


## 10. Superfície efetiva da API Dynarmic

A leitura dos headers públicos A32 confirma que o adaptador precisa satisfazer estes contratos:

| API pública Dynarmic | Papel no Aceris |
|---|---|
| `Dynarmic::A32::Jit::Run()` / `Step()` | Executar um bloco ou uma instrução e devolver a razão de parada. |
| `Regs()`, `ExtRegs()`, `Cpsr()`, `SetCpsr()` | Trocar registradores gerais, banco VFP e CPSR com o contexto guest selecionado. |
| `ClearCache()`, `InvalidateCacheRange()` | Invalidar código recompilado após alterações no espaço executável guest. |
| `ClearExclusiveState()` | Invalidar reservas de acesso exclusivo no mesmo ciclo do kernel/memória Aceris. |
| `UserCallbacks::MemoryReadCode` e `MemoryRead8/16/32/64` | Buscar código e ler memória por meio da camada permission-aware do processo. |
| `UserCallbacks::MemoryWrite8/16/32/64` | Escrever dados respeitando D-cache, mapeamentos e efeitos colaterais do Aceris. |
| `MemoryWriteExclusive8/16/32/64` | Implementar operações exclusivas; os callbacks padrão retornam falso, então não podem ficar no default. |
| `UserCallbacks::CallSVC` | Parar/entregar a chamada SVC ao dispatcher HLE existente e retomar depois. |
| `UserCallbacks::ExceptionRaised` | Encaminhar exceções ARM ao modelo de faults/IRQ do Aceris. |
| `UserCallbacks::AddTicks`, `GetTicksRemaining`, `GetTicksForCode` | Integrar custo de instrução ao budget, relógio virtual e deadlines do scheduler. |
| `Dynarmic::A32::Coprocessor` | Implementar operações CP15 de uma e duas palavras, operações internas e transferências de coprocessador. |
| `Dynarmic::ExclusiveMonitor` | Compartilhar reservas entre CPUs guest e invalidar após escritas concorrentes. |

### Lacunas que não podem ser escondidas pelo wrapper

- O callback de exclusive write possui implementação padrão que retorna `false`. Deixar esse default silenciosamente ativo faria operações STREX falharem mesmo com o JIT executando instruções corretamente.
- Se `MemoryReadCode` sinaliza código imutável/read-only ou se o JIT recebe um ponteiro de fast memory, o Aceris precisa invalidar a faixa correta após qualquer escrita/alteração de backing. O `Arm11CodeAddressSpace` também executa permissões e efeitos de cache, então a otimização de fastmem não pode ignorar o seu contrato.
- `GetTicksRemaining` deve refletir o orçamento efetivamente disponível. Usar somente o budget inicial do frame pode fazer o JIT passar por cima de uma interrupção ou timeout agendado no meio da fatia.
- O callback SVC precisa distinguir chamada tratável, IPC pendente, processo encerrado e SVC não implementada. Retornar direto ao JIT sem executar o dispatcher quebraria as chamadas de serviço que já funcionam no Aceris.

Essa superfície de callbacks deve tornar-se a lista de conformidade do adaptador. Nenhum callback pode ser marcado como concluído só por retornar um valor neutro.
