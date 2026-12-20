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
