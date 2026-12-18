# Arquitetura de save states

> Estado em 27/11/2026: o formato de contêiner versionado e o armazenamento durável em slots estão implementados. A captura/restauração integral de System e os controles Save/Load da interface ainda não estão disponíveis. Não apresentar o subsistema como concluído.

## Save de jogo não é save state

O Aceris já possui persistência de arquivos de save do próprio jogo por meio de fs:USER e do armazenamento host. Isso permite ao guest gravar seus próprios arquivos, mas não congela a execução do emulador.

Um save state deve retomar a máquina no mesmo ponto da execução: registradores, memória, threads, handles, serviços, GPU, áudio e operações pendentes precisam permanecer coerentes.

## Inventário de estado que precisa ser capturado

O agregado atual System mantém, entre outros componentes:

- Arm11Core e Arm11ProcessSession: contexto ARM11, execução, threads, memória do processo, estado de kernel, handles, sessões IPC, eventos e chamadas suspensas.
- InputState, HidService, AptService, FsState e operações pendentes: entrada publicada ao guest, estado de applet, sessões de filesystem e operações que aguardam conclusão.
- DspService, Dsp, CsndService e CsndAudio: RAM DSP, pipes, vozes, buffers em reprodução, semáforos, eventos, canais CSND, temporização e filas emuladas.
- GspServiceRegistry, estados de busy/AcquireRight, filas GSP e MpcoreScu: sincronização entre guest, GPU e interrupções.
- Pica200, memória física/acesso DMA, sessões de renderização, LcdController e DualScreenDisplay: registradores, buffers, mapeamentos e scanout.
- Contadores de quadro e relógio virtual, inclusive o restante de uma fatia de tempo quando existir.

A lista acima é o inventário inicial baseado nos campos atuais de System; cada tipo precisa de uma política explícita de serialização e de versão própria.

## Recursos host que não devem ser copiados cegamente

Surface de janela, dispositivo de áudio, handles do sistema operacional, objetos GPU do host e pipeline caches compilados não são estado guest. Após a restauração, devem ser recriados ou invalidados com segurança.

ROM/NCCH/ExeFS/RomFS e diretórios de save do usuário são fontes externas. O estado deve guardar identidade e posições lógicas necessárias para reabrir os mesmos recursos, não serializar ponteiros ou caminhos temporários do processo. A gravação normal de save data do jogo deve permanecer fora do arquivo do save state.

GameIdentity atualmente contém apenas Title ID e omite revisão; homebrew 3DSX pode não ter Title ID. O save state usa uma identidade independente: SHA-256 do arquivo de imagem completo, calculado em fluxo com memória limitada, mais Title ID opcional. A comparação é intencionalmente estrita: arquivos repacotados ou com bytes diferentes são identidades distintas, mesmo que executem o mesmo programa. Caminho e nome do arquivo não entram no cálculo.

## Envelope binário v1

O módulo aceris_core::save_state implementa um envelope little-endian:

| Campo | Tamanho |
|---|---:|
| Magic ACRSTATE | 8 bytes |
| Versão do formato | 2 bytes |
| Tamanho do cabeçalho | 2 bytes |
| Flags reservadas | 4 bytes |
| Title ID opcional (zero quando ausente) | 8 bytes |
| SHA-256 do arquivo de imagem completo | 32 bytes |
| Número do quadro | 8 bytes |
| Tempo virtual em ns | 8 bytes |
| Comprimento do payload | 8 bytes |
| CRC-32 do payload | 4 bytes |
| Palavra reservada | 4 bytes |

O payload é opaco nesta primeira etapa. O decodificador valida assinatura, versão, cabeçalho, flags, identidade exata, limites, tamanho total e checksum antes de aceitar o conteúdo. O limite defensivo inicial do payload é 512 MiB; qualquer revisão desse limite deve ser baseada no tamanho máximo real dos mapas de memória e no orçamento das plataformas.

O CRC-32 detecta corrupção acidental; não autentica o arquivo e não substitui uma política de integridade/segurança se os estados forem compartilhados entre usuários.

### Tabela interna de seções — ACRPAYLD v1

O módulo também implementa um segundo contêiner, usado como payload do arquivo externo:

| Campo | Tamanho |
|---|---:|
| Magic ACRPAYLD | 8 bytes |
| Quantidade de seções | 4 bytes |
| Flags reservadas | 4 bytes |

Cada seção contém um cabeçalho de 24 bytes: ID (u32), versão do componente (u16), flags (u16), comprimento (u64), CRC-32 (u32) e palavra reservada (u32), seguido pelos bytes do componente.

Os IDs devem ser não-zero, versões devem ser não-zero e IDs duplicados são rejeitados. A ordem de inserção é preservada para produzir arquivos reproduzíveis. O limite atual é 32 seções e o tamanho total continua sujeito ao limite de 512 MiB. Flags ainda não definidas são rejeitadas. Seções desconhecidas podem ser preservadas pelo contêiner, mas um futuro restaurador deve rejeitar IDs desconhecidos quando forem obrigatórios para a versão da máquina.

O contêiner é infraestrutura de enquadramento; cada subsistema mantém um codec com sua própria versão.

Já há serializers para o contexto arquitetural ARM11 (registradores, bancos, SPSRs, CP15, TLB, VFP e monitores exclusivos), para o scheduler/threads (contextos por thread, estados, prioridade, ordem de prontidão e relógio virtual) e para a RAM física GPU/CPU (páginas esparsas, reservas lineares de FCRAM e gerações de monitores exclusivos).

O codec de RAM física usa o magic ACGPUMEM v1: cabeçalho de 24 bytes com contagens de páginas, alocações e monitores; cada página materializada armazena o número da página e seus 4096 bytes; alocações guardam base/tamanho; monitores guardam endereço/geração. A restauração valida todos os registros em estruturas temporárias e atualiza o Arc compartilhado apenas após a validação completa, preservando os clones já mantidos pelos subsistemas.

Os IDs estáveis reservados em código são: 1 metadados do sistema, 2 CPU ARM11, 3 memória do processo, 4 kernel, 5 PICA200, 6 GSP/LCD, 7 DSP, 8 CSND, 9 HID/entrada/APT, 10 filesystem, 11 GPU_PHYSICAL_MEMORY, 12 SHARED_BACKINGS e 13 ARM11_PROCESS_RUNTIME. Os IDs 4, 11, 12 e 13 já possuem codecs de componente, mas ainda não formam uma captura/restauração integral de System; os demais componentes ainda precisam de seus codecs e da integração segura.

O catálogo SHARED_BACKINGS guarda cada root esparso uma vez, atribui slots estáveis durante a montagem do snapshot e recria views por (slot, offset, comprimento). Ao restaurar, as views que pertenciam a um mesmo root voltam a compartilhar a mesma alocação, em vez de receber cópias independentes. O codec do catálogo está pronto, mas a montagem global ainda precisa coletar referências de todos os address spaces, kernel objects e serviços HLE antes de salvar a máquina inteira.

### Estado do kernel ARM11 — ACKERNEL v1

A seção KERNEL (ID 4) agora possui um codec binário próprio, com versão, limites de quantidade e validação antes da substituição da tabela ativa. O payload registra objetos vivos e aposentados, handles duplicados, registro de serviços, referências de espera, pinos de WaitSynchronizationN, handoffs e o próximo handle. Os tipos cobertos são threads, eventos, mutexes, semáforos, timers, memory blocks, resource limits, portas, endpoints de sessão IPC, sessões HLE e address arbiters.

Os memory blocks guardam somente (slot, offset, tamanho, permissões). Os bytes e as gerações dos monitores exclusivos continuam em SHARED_BACKINGS, evitando duplicação e preservando aliases entre address spaces, handles e serviços. A decodificação constrói uma tabela temporária e valida referências entre handles, objetos, endpoints de sessão, portas, filas e registros de serviço antes de trocar a tabela ativa.

A sessão ARM11 expõe a gravação e restauração desta seção, que deve ocorrer depois da reconstrução do catálogo SHARED_BACKINGS. Testes cobrem round-trip de eventos/mutexes/aliases e shared memory, além da rejeição de payload malformado sem alterar a tabela corrente.

**Limite desta etapa:** o codec cobre a tabela de objetos do kernel, não todos os campos de sincronização mantidos por Arm11ProcessSession (deadlines, arbiters em espera, WaitSynchronizationN pendente e bindings de interrupção), nem os estados de DSP/CSND/GSP/PICA/LCD/filesystem. Portanto, ainda não é um snapshot integral nem pode ser conectado diretamente ao Save/Load da interface.

### Estado pendente da sessão ARM11 — ARM11_PROCESS_RUNTIME v1

A seção 13 preserva o PID do processo, a linha IRQ externa, deadlines de espera, a fila de address arbiters, listas pendentes de WaitSynchronizationN (wait-any e wait-all) e bindings de interrupção SVC. A decodificação limita contagens, verifica IDs de thread, endereços alinhados e tipos de destino de interrupção; a tabela de interrupções é reconstruída temporariamente antes de substituir o estado atual da sessão.

Esta seção complementa, mas não substitui, ARM11_CPU e KERNEL: scheduler/contextos por thread continuam na seção 2; objetos e handles continuam na seção 4. A coerência cruzada entre todos esses dados ainda deve ser validada pelo agregador System durante a restauração completa.

O caminho de API também está conectado: SaveStateFile::from_sections cria o envelope externo a partir de uma tabela validada, e decode_sections recupera a tabela interna depois que o arquivo externo foi validado para a identidade do jogo.

### Armazenamento durável em slots — ACRS v1

O módulo `aceris_core::save_state_store` implementa armazenamento em disco independente da interface:

- Dez slots numerados por título, em diretórios derivados do Title ID (quando disponível) e do SHA-256 obrigatório do arquivo de imagem completo. O caminho não depende do nome nem do local original do arquivo carregado.
- Cada gravação cria um temporário exclusivo com `create_new`; após escrita integral e `sync_all`, faz `rename` no mesmo diretório para publicar a geração final. Temporários de processos interrompidos não são listados nem carregados. Arquivos finais anteriores nunca são abertos para sobrescrita.
- A leitura percorre as gerações da mais recente para a mais antiga e valida o envelope/checksum e a identidade exata antes de devolver o estado. Uma geração parcial ou corrompida é ignorada, permitindo fallback para uma gravação anterior.
- Após uma gravação bem-sucedida, o armazenamento mantém as três gerações mais recentes do slot. Arquivos de outros títulos e slots não são afetados.
- O módulo possui testes sintéticos para slots independentes, separação por identidade, recuperação de geração corrompida/interrompida, retenção, slots inválidos e slots vazios.

A gravação do arquivo escreve o cabeçalho fixo e o payload em duas chamadas de escrita, sem montar uma segunda `Vec` contendo o arquivo inteiro. O CRC-32 é calculado sobre o payload antes da publicação; o payload continua residente no `SaveStateFile`, e isso ainda não é um serializer incremental do estado da máquina.

A sincronização do arquivo é obrigatória; a sincronização do diretório é best-effort por diferenças entre sistemas de arquivos/plataformas. O armazenamento ainda não está conectado ao menu nem captura estado da máquina. A API só aceita um `SaveStateFile` já construído, e o agregador de snapshot de `System` continua pendente. O armazenamento por gerações também não substitui validação de identidade nem checksum do formato.

### Cálculo e vínculo da identidade da imagem

O módulo `aceris_core::save_state_identity` calcula SHA-256 de byte zero até EOF em blocos de 64 KiB, sem carregar o arquivo inteiro. O leitor `Read + Seek` volta à posição original mesmo após a leitura bem-sucedida; Title ID zero é rejeitado e ausência de Title ID é válida para imagens sem essa metadata.

`SaveStateStore` oferece `save_for_image_path`, `save_for_image_reader`, `load_for_image_path` e `load_for_image_reader`. Esses métodos calculam a identidade da imagem selecionada e a comparam ao estado antes de salvar ou carregar. Uma imagem renomeada com bytes idênticos continua usando o mesmo slot; qualquer diferença de bytes cria uma identidade distinta.

A identidade é exata para o arquivo inteiro, não para um conteúdo normalizado. A API está disponível e ligada ao armazenamento, mas os loaders e o agregador de snapshot de `System` ainda não a chamam automaticamente.

## Próximas etapas obrigatórias

1. Integrar o cálculo SHA-256 do arquivo de imagem completo aos loaders suportados, inclusive 3DSX, preservando o leitor e recusando estados quando a identidade não puder ser confirmada.
2. Definir seções de payload com ID, versão, tamanho e checksum próprios. Implementar serializers pequenos por componente e testes de round-trip.
3. Implementar captura apenas em fronteira segura de quadro, com DSP/CSND, GPU, IPC e scheduler pausados em um ponto consistente.
4. Restaurar em estado temporário: validar todas as seções e referências primeiro; só substituir a máquina ativa depois que a reconstrução completa for bem-sucedida. Uma falha não pode deixar metade do estado antigo e metade do novo.
5. Adicionar escrita em arquivo temporário, flush e substituição atômica multiplataforma. Falha de gravação não pode destruir o slot anterior.
6. Testar continuação determinística: salvar, executar N quadros, restaurar e comparar registradores, memória guest, eventos, imagem e sequência de áudio de uma fixture sintética.
7. Só então integrar slots, nomes, timestamps e Save/Load ao menu rápido em desktop e Android.

## Critérios de aceite

- Estado incompatível, truncado, corrompido, excessivamente grande ou de outro jogo é rejeitado antes de alterar a máquina ativa.
- Save e load preservam processos, memória, interrupções, sincronização GSP/PICA, estado interno DSP/CSND e relógio virtual.
- Buffers de saída do host são limpos/recriados sem perder o estado interno da emulação nem duplicar áudio.
- Falha ao salvar preserva o slot válido anterior.
- Testes automatizados, boot homebrew contínuo e validação em desktop e Android são registrados.
- Nenhuma ROM, firmware, chave ou dado extraído é armazenado no repositório.

## Identidade da imagem ativa no carregamento

Os fluxos principais desktop e Android usam `load_executable_file_with_identity`, no módulo `aceris_core::loaded_image`. Após o carregador aceitar o executável, essa API calcula o SHA-256 em fluxo sobre os bytes do arquivo completo e devolve `LoadedImageIdentity`, que reúne o formato, o `GameIdentity` validado (se houver) e o `SaveStateIdentity`.

Para 3DSX, o Title ID permanece ausente, mas os bytes completos fornecem a identidade necessária para separar os slots de homebrew. A identificação não usa caminho ou nome e não normaliza arquivos repacotados. O arquivo selecionado deve permanecer inalterado durante o carregamento.

O desktop retém o resultado durante a sessão; o app Android o expõe por `App::active_image_identity()` e limpa o valor ao sair do jogo. As entradas C ABI especializadas que recebem chaves explicitamente ainda não foram conectadas a esse wrapper.

**Limite mantido:** a identidade agora acompanha os fluxos principais de carregamento, mas ainda não existe captura/restauração integral de `System`, safe point coordenado nem Save/Load funcional na interface. O fingerprint não é um snapshot da máquina e não comprova compatibilidade com jogos.
