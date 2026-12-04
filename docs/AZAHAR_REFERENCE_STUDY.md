# Estudo de referência técnica — Azahar e interrupções GSP

**Data da consulta:** 23/11/2026  
**Escopo:** estudo comportamental de GSP/GPU e comparação com o modelo GIC do Aceris.  
**Política:** nenhuma implementação, teste, fixture, shader, patch, asset ou estrutura de código do Azahar foi incorporada. A alteração do Aceris foi desenhada independentemente em Rust.

## Fontes consultadas

### Azahar

- Repositório: https://github.com/azahar-emu/azahar
- Revisão observada durante a consulta: `4a147c509571a3d16a06abe679fe1339dbbdbfd7` (branch `master`).
- Licença do repositório: GNU General Public License v3.0 (GPL-3.0).
- Área de comportamento GSP consultada: `src/core/hle/service/gsp/gsp_gpu.cpp` e `src/core/hle/service/gsp/gsp_gpu.h`.
- PR #2095: https://github.com/azahar-emu/azahar/pull/2095 — fila de interrupções GPU, eventos de conclusão e temporização opcional.
- PR #2273: https://github.com/azahar-emu/azahar/pull/2273 — ciclo de vida GSP, framebuffer/VRAM compartilhados e ordenação de eventos.

### Referências independentes de hardware

- ARM, ARM11 MPCore TRM, DDI0360 r2p0: https://support.arm.com/documentation/ddi0360/f/mpcore-distributed-interrupt-controller/interrupt-distributor
- 3dbrew, ARM11 Interrupts: https://3dbrew.org/wiki/ARM11_Interrupts

## Perguntas técnicas

1. Como distinguir interrupções de VBlank das interrupções de conclusão de comandos GPU?
2. Como o modelo GSP trata eventos que chegam enquanto a fila relay está cheia?
3. Qual semântica é necessária para uma fonte GIC configurada como level-sensitive?
4. O que não deve ser aproximado sem medição independente de hardware?

## Observações

- O comportamento estudado no Azahar separa PDC0/PDC1, associados ao VBlank já agendado, de outras conclusões GSP. Dependendo da opção de temporização, conclusões não-VBlank podem receber atrasos modelados antes de o evento ser entregue.
- O código consultado contém valores de referência de 300.000 ns para o atraso síncrono e 1.000.000 ns no caso especial de conclusão PPF associado a cópia de textura atrasada. Esses valores são próprios do modelo de compatibilidade daquele projeto, não uma especificação do hardware.
- A discussão do PR #2095 explica que o backend GPU síncrono pode fazer uma operação parecer instantânea ao guest; temporização opcional foi introduzida para aproximar resultados observados em hardware. A discussão do PR #2273 destaca ordenação de eventos e comportamento de framebuffer/VRAM como aspectos importantes para compatibilidade.
- A fila relay do Aceris já representa o ring de 0x34 slots, o threshold PDC de 0x20, contadores de PDC perdidos, ignore-PDC e erro de fila cheia. O estudo não justificou duplicar esse código nem substituir suas regras.
- A tabela pública de interrupções ARM11 lista PSC0/PSC1/PDC0/PDC1/PPF/P3D nos IDs 0x28–0x2D e os descreve como level-sensitive. A configuração efetiva deve continuar a ser confrontada com o caminho de assert/clear de cada dispositivo.
- O TRM distingue fontes edge-triggered e level-sensitive: na modalidade level, a linha da fonte precisa ser desassertada pelo dispositivo; limpar apenas o estado pending do controlador não substitui a limpeza da causa no periférico.

## Mudança original aplicada no Aceris

Commit: `40238cef5728a579e2205be3b8f38356ec66b435`  
Arquivo: `crates/aceris-core/src/cpu/mpcore_gic.rs`

O modelo anteriormente guardava somente o nível da entrada do timer privado. A alteração generalizou isso para um vetor de níveis de entrada com 128 posições e introduziu `set_interrupt_input_level(interrupt_id, asserted)`.

O contrato agora é:
- IDs fora de 0..127 são rejeitados.
- Uma entrada edge-triggered registra uma transição low-to-high; a queda posterior não apaga o pending já latched.
- Uma entrada level-triggered permanece pending enquanto a linha está assertada e não está active.
- Ao reconhecer a interrupção, o controlador move pending para active.
- Após EOI, uma fonte level-triggered ainda assertada volta a pending; se o dispositivo já limpou a linha, ela não é reapresentada.
- O timer PPI 29 continua usando a mesma API especializada, agora delegada ao mecanismo genérico.

Foram adicionados quatro testes sintéticos para: reassert após EOI enquanto PSC0 continua alto; limpeza de P3D antes de acknowledge; pulso edge-triggered de PSC1; e rejeição do ID 128.

## Limites e próximas tarefas

- Esta mudança fornece o contrato genérico do GIC; **não conecta ainda** as fontes físicas GSP ao distribuidor. Antes disso, cada caminho de conclusão GPU precisa definir quando a linha correspondente é assertada e quando é limpa, sem usar o evento relay como substituto automático do estado elétrico do dispositivo.
- Não foram copiados os atrasos de 300 us ou 1 ms do Azahar. O Aceris ainda precisa de um modelo de eventos/relógio virtual e evidência independente que justifique latências por operação.
- Próxima integração: ligar, em separado, cada conclusão PICA200/GSP à respectiva entrada GIC; limpar a fonte no ponto correto do ciclo de vida; e testar pending/active, EOI, relay queue, event handle e wake-up guest em conjunto.
- Multi-core/afinidade, FIQ e a temporização ciclo-a-ciclo continuam fora do escopo desta alteração.

## Registro de autoria e independência

A consulta ao Azahar serviu para formular perguntas de compatibilidade e identificar comportamentos observáveis. Nenhum trecho de código foi reutilizado ou traduzido. O código Aceris tem API, estado, implementação e testes próprios em Rust. A evidência observada em outro emulador não é tratada como prova de comportamento físico; as referências independentes de ARM e 3dbrew e os testes futuros continuam necessários.


## Complemento — máquina de estados correta do GIC e encaminhamento SPI

A documentação ARM consultada durante a implementação confirma dois detalhes que agora são refletidos nos testes Aceris:

1. Para uma fonte level-sensitive, se o processador reconhece o interrupt lendo IAR enquanto a linha do periférico continua alta, o estado passa de Pending para **Active + Pending**. Quando o periférico desasserta a linha, o estado passa para Active. O EOI então encerra Active. Se a fonte ainda estiver alta quando EOI ocorrer, o interrupt regressa a Pending.
2. Um ID Active + Pending não é encaminhado novamente ao mesmo CPU interface enquanto permanece Active. A presença do bit pending pode ser observada no distribuidor, embora HPPIR/IAR apresentem outro ID elegível ou o ID espúrio nesse intervalo.

Fontes:
- ARM GIC fundamentals: https://support.arm.com/documentation/198123/latest/Arm-GIC-fundamentals
- ARM GIC Architecture Specification — general handling: https://support.arm.com/documentation/ihi0048/b/Interrupt-Handling/General-handling-of-interrupts?lang=en
- 3dbrew ARM11 Interrupts: https://3dbrew.org/wiki/ARM11_Interrupts
- 3dbrew GSP Shared Memory: https://3dbrew.org/wiki/GSP_Shared_Memory

A tabela de interrupções ARM11 do 3DS lista PSC0/PSC1/PDC0/PDC1/PPF/P3D em 0x28–0x2D como level-sensitive e 1-N. O mapa GSP shared memory descreve a fila de interrupções por cliente (0x40 bytes), o limite de 0x34 entradas e o threshold PDC de 0x20. PDC é entregue a todos os processos; os outros eventos seguem para o cliente com rendering rights.

**Limite preservado:** isso não prova, por si só, que a fila relay é a própria linha física de IRQ nem determina o instante em que cada fonte deve baixar. A ligação de cada operação GSP ao nível GIC continua pendente até seu contrato de assert/clear estar estabelecido independentemente.

### Implementação Aceris correspondente

- Commit `40238ce`: estado de nível físico genérico para os 128 IDs.
- Commit `3c5bea7`: fixtures SPI configuram ITARGETSR para CPU0; habilitar o SPI não substitui o roteamento de alvo.
- Commit `3d2123e`: fonte level-sensitive continua pending durante active, formando Active + Pending, e desassertion remove pending antes do EOI.
- Commit `bc0bd02`: regressão guest-visible lê GICD_ISPENDR durante Active + Pending e confirma a limpeza após desassertion.

A implementação está em Rust original no arquivo `crates/aceris-core/src/cpu/mpcore_gic.rs`; não foi incorporado código do Azahar.


## Complemento — DSP, áudio e contrato de inicialização RecvData (04/12/2026)

**Referência Azahar:** revisão `e1dc327f9cac186b2cf37d6fc9ef59db98613998` da branch `master`.

**Proveniência e licença dos arquivos consultados:**
- `src/audio_core/hle/hle.cpp` — cabeçalho GPLv3. Consulta do comportamento HLE de `RecvData`, `RecvDataIsReady`, `PipeWrite`, inicialização e estado de energia do DSP.
- `src/core/hle/service/dsp/dsp_dsp.cpp` — cabeçalho GPLv3. Consulta dos descritores IPC e do despacho de `dsp::DSP`.
- A interface declarada em `src/audio_core/dsp_interface.h` também foi consultada para confirmar o contrato de leitura de registradores, readiness e pipes; cabeçalho GPLv3.

**Referências independentes:**
- 3dbrew — [DSP Services](https://www.3dbrew.org/wiki/DSP_Services): comandos e cabeçalhos IPC.
- 3dbrew — [DSP Binary](https://www.3dbrew.org/wiki/DSP_Binary): layout DSP1 e flags no byte `0x10F).
- libctru — [ndsp.c](https://github.com/devkitPro/libctru/blob/master/libctru/source/ndsp/ndsp.c): sequência pública de inicialização, consulta de estado, inicialização do pipe de áudio e espera por eventos.

### Fatos observados e regra aplicada

1. No HLE do Azahar, `RecvData(0)` retorna **0 quando o DSP está ligado** e **1 quando está desligado ou dormindo**. `RecvDataIsReady(0)` informa se a leitura pode ser concluída sem aguardar uma transição de sono.
2. O formato DSP1 documenta `flags.bit0` no byte `0x10F): quando ativo, o módulo DSP consulta os três registradores de dados e espera receber o valor 1.
3. A rotina pública de inicialização NDSP escreve o comando de inicialização no pipe 2, consulta o evento de interrupção e lê a lista de endereços das estruturas compartilhadas. O sinal de estado do DSP é separado do simples fato de o componente ter sido carregado.
4. A implementação HLE observada no Azahar não executa instruções DSP e contém simplificações próprias; portanto, seu comportamento serve de referência de compatibilidade, não de prova integral do hardware.

### Implementação Aceris independente

Commits:
- `bb6b4a5` — preserva o sinalizador DSP1 `0x10F.bit0` após a validação e o carregamento atômico da imagem.
- `1642210` — conecta `RecvData` e `RecvDataIsReady` ao estado do motor DSP; `RecvData(0)` distingue DSP desligado/ligado, o sinalizador DSP1 habilita a resposta esperada nos registradores 0–2, e registradores fora do escopo retornam erro de enumeração. O unload limpa o override específico do componente.
- Foram adicionados testes unitários para a transição desligado → ligado → desligado, para o comportamento dos três registradores com a flag DSP1 e um teste IPC de inicialização.

**Limites mantidos:** a temporização de suspensão/transição ainda não é modelada; o interpretador de instruções DSP não existe; a assinatura RSA do DSP1 não é verificada; captura, efeitos e outros caminhos de áudio continuam parciais. Os testes automatizados e a CI não substituem validação com hardware 3DS ou com um homebrew/jogo real.

Nenhum código-fonte, teste, fixture, shader ou asset do Azahar foi copiado, traduzido ou adaptado. A implementação Aceris permanece original e escrita em Rust.
