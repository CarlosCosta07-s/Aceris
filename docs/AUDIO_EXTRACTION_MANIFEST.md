# Manifesto de extração — subsistema de áudio

**Data da revisão:** 20/12/2026  
**Branch Aceris:** `main`  
**HEAD Aceris analisado:** `3071192d4b4bbb91284a2943c80f712994084dda`  
**Fonte de comparação:** `rfandango/azahar-rf` no commit `c6b535df8e9e157a91fa0f82ff7ab5872749cd73`

## Decisão

**Nenhuma unidade HLE de áudio desta revisão foi aprovada para importação.** O Aceris já contém implementações próprias de DSP, CSND e AAC; em alguns pontos seu caminho é mais completo que a fonte RF fixada. Em outros, a fonte RF possui as mesmas limitações ou contém stubs. Importar o subsistema inteiro duplicaria estado, protocolos e dependências sem resolver o bloqueio de áudio audível observado no frontend.

Esta análise permanece na fase de inventário. Não altera o runtime, não adiciona um segundo motor de áudio e não copia fontes upstream.

## 1. DSP HLE — fontes e cobertura

### Aceris observado

- `crates/aceris-core/src/dsp.rs`: protocolo de memória compartilhada NDSP, 24 vozes, filas de buffers, PCM8, PCM16 e DSP-ADPCM mono; modos de interpolação polifásica, linear e zero-order hold; filtros simples e biquad; três buses, retornos AUX, ramps de ganho e delay; estado/saída do DSP e pipe de áudio.
- `crates/aceris-core/src/dsp/polyphase.rs`: três tabelas de coeficientes, 128 fases e quatro taps por fase.
- `crates/aceris-core/src/dsp_aac.rs`: mensagens de 32 bytes do binary pipe e backend AAC por Symphonia.
- `crates/aceris-core/src/csnd.rs`: unidade CSND separada.

O próprio código documenta limites: carry exato de interpolação entre buffers ainda não confirmado em hardware; reverb, compressor, surround real, ADPCM estéreo e captura DSP não estão completos. A interpolação polifásica está implementada, mas sua fidelidade ainda precisa de validação externa.

### Comparação por unidade RF

| Unidade RF | Resultado observado no commit fixado | Situação no Aceris | Decisão |
|---|---|---|---|
| `src/audio_core/hle/source.cpp/.h` | Decodifica PCM8/PCM16 e ADPCM mono, processa filas, interpolação e filtros por voz. No modo polifásico, o caminho ainda chama interpolação linear; atualizações parciais de buffer para PCM8 e ADPCM estão marcadas como não implementadas. ADPCM exige mono. | O Aceris já cobre PCM8/PCM16, ADPCM mono, filas, interpolação polifásica própria, linear e ZOH. A atualização parcial permite encurtar o buffer/alterar loop sem ultrapassar os samples já decodificados. | **Não importar.** O RF não preenche lacuna que justifique substituir ou duplicar o caminho atual. Manter a semântica de update parcial como item de teste, não como equivalência já provada. |
| `src/audio_core/hle/filter.cpp/.h` | Filtros simples e biquad por canal, com estado separado. | O Aceris já implementa ambos em `SourceFilters`. | **Não importar.** A cobertura é equivalente em alto nível; testes de vetores e arredondamento devem determinar qualquer diferença restante. |
| `src/audio_core/hle/mixers.cpp/.h` | Três buses, dois buses auxiliares e downmix mono/estéreo. A saída surround cai no caminho estéreo; limiter/compressor não estão implementados. | O Aceris já tem os três mixers, retornos AUX e saída mono/estéreo. O formato identificado como surround ainda não representa saída surround real. | **Não importar.** O RF também não implementa surround ou compressor. |
| `src/audio_core/hle/effects.cpp/.h` | Delay funcional; `ReverbEffect::Reset`, parse e processamento permanecem TODO/stub. | O Aceris já possui delay por bus. Reverb não está implementado. | **Não importar.** O upstream não contém a solução de reverb ausente. |
| `src/audio_core/hle/shared_memory.h` e `hle.cpp/.h` | Layout, sincronização e ciclo de vida do engine HLE dependem do runtime Azahar, memória, timing e estado de aplicação. | O Aceris já possui protocolo NDSP e estado de sessão próprios. | **Não importar como pacote.** Uma migração exigiria substituir contratos centrais e criaria um segundo dono do estado DSP. |
| `src/audio_core/hle/aac_decoder.cpp/.h` | Decoder AAC por FAAD2, com protocolo binário guest semelhante e dependência externa de decoder. Os comandos SaveState/LoadState/Shutdown são reportados como não implementados, embora respondam sucesso. | O Aceris já tem pipe de 32 bytes e backend Symphonia em `dsp_aac.rs`. | **Não importar.** A dependência FAAD2 não é uma melhoria automaticamente superior nem uma lacuna de protocolo. Comparar a semântica de Init e formatos ADTS por testes direcionados. |

### Divergências DSP que continuam abertas

1. **Interpretação do comando Init do AAC:** o RF reporta erro quando não consegue abrir o decoder; no Aceris, o backend é reiniciado e o comando responde sucesso. Deve haver teste com backend indisponível/erro de inicialização antes de decidir a semântica guest.
2. **Falha de decode AAC:** ambos mantêm resposta de fallback para evitar interromper o guest, mas a descrição do frame e a memória de destino precisam ser comparadas com casos de erro e buffers malformados.
3. **Atualização parcial do buffer:** a fonte RF só trata PCM16 nesse caminho e marca PCM8/ADPCM como não implementados. O Aceris atualiza o limite lógico e o loop do buffer já carregado, sem redecodificar nem permitir extensão além dos samples existentes. Isso não prova equivalência de hardware.
4. **ADPCM estéreo:** o código RF exige mono; o decoder DSP Aceris também só produz um fluxo ADPCM e o duplica nos dois canais. Não há implementação pronta a extrair nesta revisão.
5. **Efeitos incompletos:** reverb, compressor, surround efetivo e captura não podem ser obtidos dos stubs RF.

## 2. CSND

### Fontes RF

- `src/audio_core/csnd.cpp/.h`
- `src/core/hle/service/csnd/csnd_snd.cpp/.h`

O núcleo CSND RF modela 32 canais, PCM8, PCM16, IMA-ADPCM e interpolação linear. O próprio código mantém os canais PSG square/noise sem geração de amostras; unidades de captura e seus registradores são somente armazenados, sem captura de áudio.

### Comparação com Aceris

`crates/aceris-core/src/csnd.rs` já tem modelo independente dos 32 canais, reprodução PCM8/PCM16/IMA-ADPCM e protocolo do serviço. Também documenta PSG em silêncio e captura apenas como bookkeeping. Portanto, não foi encontrada diferença funcional pronta que justifique extrair o CSND inteiro ou os handlers do serviço.

**Não importar:** o código RF preserva limitações equivalentes e depende de `MemorySystem`, registradores/serviço, Boost serialization e convenções internas do runtime C++. A próxima investigação de CSND deve buscar uma implementação real de PSG e captura em outra fonte técnica ou em especificação verificável; não há solução neste commit RF.

## 3. Saída de áudio e frontend

A comparação HLE não resolve a falha de inicialização de som documentada no Aceris. `docs/FRONTENDS.md` informa que existem sinks desktop (ALSA, WinMM e AudioQueue/CoreAudio) e AAudio no Android, mas que o homebrew de ensaio ainda falha em `Sound.init` e não há confirmação de áudio audível.

O sink do host, o transporte DSP guest e o serviço HLE são camadas distintas. Importar `cubeb_sink.cpp` ou o engine HLE RF não é correção demonstrada para a falha `Sound.init`. O próximo passo adequado é isolar qual IPC/serviço falha, capturar o código de retorno e verificar o fluxo de buffers até AAudio/ALSA/etc., mantendo os sinks atuais.

## 4. Dependências, licenças e acoplamento

- As fontes HLE DSP consultadas (`source.cpp`, `mixers.cpp`, `effects.cpp`, `filter.cpp`, `aac_decoder.cpp`) contêm avisos GPL-2.0-or-later. A unidade `csnd.cpp/.h` consultada contém aviso GPL-3.0-or-later.
- O decoder AAC RF usa FAAD2; o Aceris usa Symphonia. Cada dependência externa deve ter revisão/licença própria antes de qualquer mudança de build.
- As unidades HLE RF usam tipos de memória, shared memory, codec, serialização, timing e interfaces do runtime Azahar. Não são bibliotecas C++ autônomas que possam ser inseridas no workspace Cargo ou na ponte Libretro existente.
- O repositório Aceris é GPL-3.0-or-later. Qualquer futura seleção de arquivos deverá preservar cabeçalhos, avisos de copyright e textos de licença, com revisão por arquivo.

## 5. Resultado para a fase de extração

| Bloco | Estado | Ação |
|---|---|---|
| Voice/source e filtros DSP | Já existente no Aceris; RF tem limitações iguais ou maiores em polifásico/updates | Não importar |
| Mixers e AUX | Já existente no Aceris | Não importar |
| Delay | Já existente no Aceris e no RF | Não importar |
| Reverb, compressor e surround | Sem implementação completa na fonte RF fixada | Buscar outra referência ou especificar implementação independente |
| ADPCM estéreo e captura DSP | Sem implementação pronta confirmada no RF | Buscar outra referência ou especificação verificável |
| CSND PCM/IMA | Já existente no Aceris; cobertura equivalente em alto nível | Não importar |
| CSND PSG/captura | Não implementados na fonte RF consultada | Não importar |
| AAC | Pipe e decoder próprios já existem no Aceris | Preservar Symphonia; fechar testes de protocolo |
| Áudio audível no host | Bloqueio está no caminho de inicialização/integração, não demonstrado como lacuna do sink | Auditar `Sound.init` e fluxo de amostras separadamente |

**Resultado:** a trilha de áudio RF está inventariada e não fornece uma unidade pronta para esta extração. Nenhum runtime foi alterado nesta revisão. A prioridade seguinte é rastrear a falha de `Sound.init` no serviço guest e verificar a entrega de samples ao backend, sem confundir isso com uma suposta implementação ausente no Azahar RF.


## 6. Serviço guest `dsp::DSP` — comparação IPC

**Fontes comparadas:**
- Aceris: `crates/aceris-core/src/system.rs`, em especial `DspService` e `dispatch_dsp_request`.
- Azahar RF: `src/core/hle/service/dsp/dsp_dsp.cpp/.h`, no commit fixado no cabeçalho deste manifesto.

O serviço guest é `dsp::DSP`. O nome `ndsp` descreve a interface de áudio compartilhada usada pelo software guest, mas não é o nome deste endpoint IPC. A falha de inicialização registrada no frontend deve ser rastreada por este serviço e pelo protocolo de memória compartilhada, sem presumir que a causa esteja no sink de áudio do host.

### Comandos DSP com diferença relevante

| IPC | Aceris | Azahar RF | Resultado da auditoria |
|---|---|---|---|
| `SetSemaphore` (0x07) | Retorna sucesso sem atualizar estado de semáforo. O comentário diz que o comportamento LLE é dono dessa operação. | Chama `system.DSP().SetSemaphore(semaphore_value)`. | **Lacuna funcional confirmada.** O caminho HLE Aceris não reproduz a operação disponível no upstream. A função depende do modelo de semáforo do DSP e do evento que acorda o guest. |
| `GetSemaphoreEventHandle` (0x16) | Cria um event handle OneShot, guarda o identificador e o devolve ao guest. | Devolve o evento de semáforo criado no construtor do serviço. O evento possui um HLE notifier ligado a `DSP().SetSemaphore(preset_semaphore)`. | **Equivalência parcial.** A criação/entrega do handle existe no Aceris; o callback acoplado ao sinal do evento não aparece no estado/dispatcher DSP consultado. Verificar a semântica do evento guest antes de conectar. |
| `SetSemaphoreMask` (0x17) | Armazena o argumento em `DspService.semaphore_mask`, sem outro uso localizado no dispatcher. | Armazena o valor como `preset_semaphore`; o upstream marca o comando como stubbed, mas esse valor é utilizado pelo notifier do evento. | **Lacuna de ligação.** Armazenar o valor não basta se o evento não o aplica ao semáforo DSP. |
| `SendData` (0x03) | Retorna sucesso sem processar os dados. | Handler nulo na tabela de comandos. | Não há implementação funcional para extrair. A resposta simplificada do Aceris não deve ser confundida com uma FIFO modelada. |
| `SendDataIsEmpty` (0x04) | Sempre responde que a FIFO está vazia. | Handler nulo na tabela. | Não há implementação pronta no RF. A resposta constante no Aceris é apenas comportamento provisório. |
| `RegisterInterruptEvents` (0x15) | Valida faixa e até seis slots e guarda os handles por tipo/canal. | Registra eventos e encaminha interrupções do DSP aos eventos. | Caminho Aceris já existe; comparar ciclos de sinalização e substituição de handle em teste, sem importar o serviço inteiro. |
| `WriteProcessPipe` (0x0D) | Lê static buffer, normaliza os campos reservados e encaminha ao engine DSP; dispara os eventos e acorda leitores pendentes. | Aplica a mesma normalização e chama o DSP engine. | Equivalente funcional em alto nível; preservar o caminho Aceris. |
| `ReadPipe`, `ReadPipeIfPossible`, `GetPipeReadableSize` (0x0E–0x10) | Implementa leitura por buffer TLS, espera quando `ReadPipe` ainda não tem todos os bytes e leitura all-or-nothing para `ReadPipeIfPossible`. | Usa o DSP pipe e a static buffer do cliente; a leitura bloqueante e a variante condicional são handlers funcionais. | Caminho presente no Aceris; precisa de teste end-to-end do handshake guest. |
| `ForceHeadphoneOut` (0x20) | No-op explícito. | Handler também marcado como stubbed. | Sem ganho de extração. |

### Interpretação e prioridade

A diferença em `SetSemaphore` e no callback do evento é a primeira lacuna do serviço DSP que merece investigação prática porque o fluxo de inicialização pode depender de sincronização com o guest. Ela é mais específica que importar o motor HLE completo e tem fronteiras identificáveis: estado de semáforo, valor preset, objeto Event e wake-up do guest.

**Isto ainda não é diagnóstico fechado de `Sound.init`.** O registro disponível só informa que o homebrew de ensaio falha na inicialização; não contém a sequência IPC que falhou, o código de retorno nem a última transição de evento. Para confirmar a causa, o próximo ensaio deve registrar, na ordem, comandos DSP recebidos, parâmetros relevantes sem dados privados, respostas IPC, registro/sinalização do evento, estado do semáforo e primeiro erro observado pelo cliente. Só então deve ser implementado um adaptador próprio no Aceris-Core.

### Elegibilidade para a futura fase de unificação

- **Candidato pequeno:** semântica `SetSemaphore` e ligação do evento ao valor preset, após validar o contrato do Event do Aceris.
- **Não importar integralmente:** `dsp_dsp.cpp/.h`, pois a classe depende de objetos kernel, sessões IPC e DSP state do Azahar.
- **Preservar:** pipe 2/3, espera de leitores, validação do buffer mapeado (tamanho/endereço), mixer e buffers de áudio já pertencentes ao Aceris.
- **Não declarar corrigido:** `Sound.init` continua sem causa confirmada e sem correção nesta revisão.


## 7. Correção de compatibilidade — DSP `LoadComponent`

A revisão do HLE completo no RF mostrou que `DspHle::LoadComponent` **não analisa** o componente DSP1: apenas registra hashes para diagnóstico. O handler IPC `DSP_DSP::LoadComponent` devolve sucesso e encaminha o buffer ao backend. A validação do cabeçalho, tabela de segmentos e hashes implementada anteriormente no Aceris era mais restritiva que o HLE upstream, apesar de o Aceris também não executar nem mapear o firmware.

A implementação foi ajustada para tratar o conteúdo como **opaco no HLE**, preservando os limites de segurança do Aceris sobre tamanho máximo, capacidade do mapped buffer e leitura do endereço guest. A rotina não interpreta o DSP1, não copia segmentos para DSP RAM e não autentica assinatura. O teste de regressão cobre um payload que não possui sequer cabeçalho DSP1 e confirma que a RAM DSP não é modificada.

Isso é uma correção de compatibilidade no caminho HLE, não a implementação de DSP LLE. O firmware ainda não é executado; o teste não demonstra que `Sound.init` já funciona nem que existe saída audível. A falha original de inicialização precisa de um teste guest real para ser considerada resolvida.
