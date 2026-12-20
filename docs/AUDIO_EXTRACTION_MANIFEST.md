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

### Comandos DSP — comparação focada no backend HLE

A comparação precisa separar o backend HLE do backend LLE do RF. O serviço IPC chama uma interface DSP polimórfica; no backend HLE, algumas operações que existem no LLE são deliberadamente no-op. Como o Aceris ainda usa HLE, a referência correta para esta comparação é `DspHle`, não `DspLle`/Teakra.

| IPC | Aceris | Azahar RF — backend HLE | Resultado da auditoria |
|---|---|---|---|
| `SetSemaphore` (0x07) | Retorna sucesso sem alterar estado do DSP. | `DspHle::SetSemaphore` é explicitamente no-op. O backend LLE, separado, escreve no registrador Teakra. | **Equivalente em HLE. Não é lacuna.** Não implementar um semáforo fictício sem executar o protocolo LLE. |
| `GetSemaphoreEventHandle` (0x16) | Cria um event handle OneShot e o devolve ao guest. | Cria um evento e instala um notifier que chama `DspHle::SetSemaphore`; essa chamada também é no-op no backend HLE. | **Equivalente em efeito HLE.** O callback só tem efeito no backend LLE. |
| `SetSemaphoreMask` (0x17) | Armazena o valor em `DspService.semaphore_mask`. | Armazena `preset_semaphore`; o valor só é consumido pelo notifier que chama `SetSemaphore`. | **Sem efeito observável adicional em HLE.** Não classificar como lacuna antes de existir DSP LLE. |
| `SendData` (0x03) | Responde sucesso sem processar uma FIFO de registrador. | Handler nulo na tabela de comandos. | Nenhuma implementação funcional pronta para extrair. |
| `SendDataIsEmpty` (0x04) | Responde que a FIFO está vazia. | Handler nulo na tabela. | Nenhuma implementação funcional pronta para extrair. |
| `RegisterInterruptEvents` (0x15) | Valida faixas/slots e guarda handles por tipo/canal. | Registra eventos e encaminha interrupções do DSP aos eventos. | O caminho principal existe em Aceris; manter testes de ciclo de vida e sinalização. |
| `WriteProcessPipe` (0x0D) | Lê static buffer, normaliza os campos reservados e encaminha ao engine DSP; dispara eventos e acorda leitores pendentes. | Aplica a normalização e chama o backend DSP selecionado. | Equivalente em alto nível para a via HLE; preservar o caminho Aceris. |
| `ReadPipe`, `ReadPipeIfPossible`, `GetPipeReadableSize` (0x0E–0x10) | Usa o buffer TLS, espera quando `ReadPipe` não tem todos os bytes e mantém leitura condicional all-or-nothing. | Usa o DSP pipe e static buffer do cliente, com handlers funcionais. | Caminho presente no Aceris; ainda precisa de teste end-to-end com cliente guest. |
| `LoadComponent` (0x11) | Agora aceita o componente como bytes opacos após validar o mapped buffer e o limite de tamanho; não executa nem mapeia firmware. | O HLE registra hashes para diagnóstico e retorna sucesso; não interpreta nem executa o componente. | **Compatibilidade HLE alinhada.** A validação estrutural anterior do Aceris foi removida por ser mais restritiva que o HLE de referência. |
| `ForceHeadphoneOut` (0x20) | No-op explícito. | Handler também marcado como stubbed. | Sem ganho de extração. |

### Interpretação e prioridade

A hipótese anterior de que `SetSemaphore` e o callback de `GetSemaphoreEventHandle` eram lacunas do Aceris estava incorreta: ela comparava a operação do backend LLE com o runtime HLE. No backend HLE do RF, ambos são no-op. O Aceris já corresponde a esse efeito e não deve inventar um registrador Teakra que não está sendo executado.

A diferença real confirmada neste recorte era `LoadComponent`: o Aceris exigia cabeçalho DSP1, tabela de segmentos e hashes; o HLE do RF trata o payload como opaco. Essa incompatibilidade foi corrigida no núcleo e ganhou um teste que envia bytes sem cabeçalho DSP1, verifica resposta de sucesso e confirma que DSP RAM não é alterada.

**`Sound.init` ainda não tem diagnóstico fechado.** O próximo teste precisa executar o mesmo homebrew em uma build atualizada, registrar a primeira resposta IPC diferente de sucesso ou a primeira falha do cliente, e acompanhar a sequência `LoadComponent` → inicialização do pipe de áudio → recebimento dos 15 descritores → registro do evento → processamento do primeiro frame. A correção de `LoadComponent` é um candidato plausível de compatibilidade, não prova de que o som já esteja funcionando.

### Elegibilidade para a futura fase de unificação

- **Sem extração HLE necessária:** `SetSemaphore`, callback do evento e `SetSemaphoreMask`; o efeito do backend HLE upstream é no-op.
- **Não importar integralmente:** `dsp_dsp.cpp/.h`, pois a classe depende de objetos kernel, sessões IPC e estado DSP do Azahar.
- **Preservar:** pipe 2/3, espera de leitores, limites do mapped buffer, mixer e buffers de áudio já pertencentes ao Aceris.
- **Próxima validação:** reproduzir `Sound.init` com o `LoadComponent` opaco e capturar o primeiro erro real, sem anunciar correção antes do ensaio.
 
## 7. Correção de compatibilidade — DSP `LoadComponent`

A revisão do HLE completo no RF mostrou que `DspHle::LoadComponent` **não analisa** o componente DSP1: apenas registra hashes para diagnóstico. O handler IPC `DSP_DSP::LoadComponent` devolve sucesso e encaminha o buffer ao backend. A validação do cabeçalho, tabela de segmentos e hashes implementada anteriormente no Aceris era mais restritiva que o HLE upstream, apesar de o Aceris também não executar nem mapear o firmware.

A implementação foi ajustada para tratar o conteúdo como **opaco no HLE**, preservando os limites de segurança do Aceris sobre tamanho máximo, capacidade do mapped buffer e leitura do endereço guest. A rotina não interpreta o DSP1, não copia segmentos para DSP RAM e não autentica assinatura. O teste de regressão cobre um payload que não possui sequer cabeçalho DSP1 e confirma que a RAM DSP não é modificada.

Isso é uma correção de compatibilidade no caminho HLE, não a implementação de DSP LLE. O firmware ainda não é executado; o teste não demonstra que `Sound.init` já funciona nem que existe saída audível. A falha original de inicialização precisa de um teste guest real para ser considerada resolvida.

O teste de integração `dsp_ndsp_style_startup_maps_ram_and_mixes_a_guest_voice` foi alinhado à sequência de inicialização documentada no libctru: `LoadComponent` opaco, evento de pipe Sticky, `RegisterInterruptEvents(PIPE, 2)`, obtenção do evento de semáforo, `SetSemaphoreMask(0x2000)`, comando de inicialização no pipe 2, chamadas HLE no-op de `SetSemaphore(0x4000)`, espera/limpeza/re-sinalização do IRQ, leitura dos 15 descritores e sinalização do evento de semáforo. O teste continua usando um cliente sintético via IPC do Aceris; não é a execução do binário libctru nem um teste em aparelho físico.

O workflow Android de diagnóstico do repositório inicializa o launcher e verifica o primeiro frame/permissões de armazenamento. Ele não inicia um jogo nem executa `Sound.init`, portanto seu sucesso isolado não valida a correção de áudio.


## 8. Rota de amostras do core até o dispositivo host

A verificação estática dos frontends não mostrou uma chamada de saída ausente:

- O core publica samples estéreo `i16` em `System::take_audio_samples`, na taxa nativa de aproximadamente 32,7 kHz, já misturando os frames DSP e CSND.
- O Android coleta esses samples após `run_frame_with_budget` em `app.rs`; `native_activity.rs` abre AAudio depois do primeiro frame de jogo apresentado e encaminha o buffer ao `AAudioOutput::feed`.
- `AAudioOutput::feed` reamostra para 48 kHz estéreo. A saída mantém uma fila host limitada a 100 ms: frames não aceitos pela chamada não bloqueante são tentados novamente no quadro seguinte; quando o limite é excedido, os frames mais antigos são descartados para impedir crescimento ilimitado da latência.
- O retorno de `AAudioStream_write` agora é contabilizado como quantidade aceita ou erro negativo. O diagnóstico Android mostra estado do stream, frames solicitados/aceitos, escritas parciais, descartes e erros, com publicação agregada por segundo.
- O desktop usa `AudioOutput::feed` para drenar `System::take_audio_samples`, reamostrar para 48 kHz e enviar ao sink ALSA, WinMM ou AudioQueue/CoreAudio.

**Limite atual:** a fila limitada evita perda silenciosa imediata em escritas parciais e mede os erros do sink, mas não reabre automaticamente um stream desconectado. Os contadores ainda precisam ser observados em aparelho físico. Esta correção do host não prova que a falha de `Sound.init` esteja no AAudio: ela ocorre na inicialização guest e precisa ser reproduzida separadamente após a alteração de `LoadComponent`.

**Limite de validação:** o workflow Android de diagnóstico usa um emulador sem áudio (`-noaudio`) e verifica launcher, primeiro frame e acesso ao diretório de jogos. Não executa um título nem mede o áudio do DSP. O caminho host está instrumentado por código, mas a entrega audível continua sem validação.

### Próxima ação da trilha de áudio

1. Executar novamente o homebrew que falhava em `Sound.init` com a nova resposta HLE de `LoadComponent` e coletar a primeira falha IPC, se houver.
2. Executar um jogo/homebrew em Android físico e verificar os contadores do AAudio, especialmente erro negativo, escrita parcial e descarte da fila.
3. Se o stream entrar em estado desconectado ou acumular erros, implementar recuperação/reabertura controlada e testar a troca de dispositivos. Não substituir o sink nem importar a camada de áudio host do RF sem evidência de que o backend atual seja a causa.
