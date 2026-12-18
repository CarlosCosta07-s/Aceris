# Roadmap de otimização de CPU e GPU

> Estado em 27/11/2026. Este documento separa otimizações implementadas, etapas seguintes e requisitos de validação. Não declara ganhos de desempenho sem medições reproduzíveis.

## Princípios

- Preservar o interpretador preciso como referência de compatibilidade e fallback.
- Manter a implementação do núcleo e das traduções em Rust, com código original do Aceris.
- Fazer otimizações em camadas: primeiro pré-decodificação, depois blocos, depois representação intermediária (IR) e somente então JIT.
- Comparar resultados entre caminho otimizado e interpretador para registradores, CPSR, memória, branches, exceções e efeitos colaterais.
- Medir desempenho em PC e Android separadamente. Uma opção experimental não é um ganho garantido.

## CPU — estado atual

### Cache de instruções A32

O cache direto atual tem 4096 entradas e é indexado pela palavra de instrução. Ele reduz a repetição da extração de campos; o cache de blocos abaixo já agrupa sequências A32 em endereços executáveis certificados.

Formas A32 pré-decodificadas pelo caminho rápido:

- Operações de dados com imediato rotacionado e registrador com shift imediato.
- LDR/STR e LDRB/STRB com deslocamento imediato.
- LDRH/STRH, LDRSB/LDRSH com deslocamento imediato e offset por registrador.
- LDM/STM com listas de registradores.
- MUL/MLA.
- UMULL/UMLAL/SMULL/SMLAL.
- SMLAxy, SMLAWy, SMULWy, SMLALxy e SMULxy.
- SMLAD/SMUAD, SMLSD/SMUSD, SMLALD/SMLSLD e SMMLA/SMMLS/SMMUL, incluindo os bits de troca/rounding.
- B/BL.

As variantes ainda não cobertas continuam no interpretador genérico, incluindo LDRD/STRD, algumas combinações sensíveis de PC e instruções não modeladas. Os helpers de execução compartilhados evitam que a rota rápida crie uma segunda implementação independente da semântica.

**Validação pendente:** existem testes diferenciais para LDM/STM, halfword imediato e por registrador e multiplicações ARM/DSP. A compilação especulativa de blocos usa uma chamada específica que não deixa faults futuros do MMU registrados antes de o PC alcançar a instrução; há regressão cobrindo fetch especulativo em região XN. Esses testes precisam ser executados em CI e localmente antes de declarar a ampliação concluída.

## CPU — próximas fases

### 1. Cache de blocos básicos

**Primeira versão implementada:** cache direto de 4096 entradas por núcleo, com até 16 instruções A32 por bloco. A implementação atual em cpu/block_cache.rs usa somente texto imutável confirmado pelo bus. A compilação só ocorre quando o bus confirma que o intervalo pertence a texto executável, contíguo e imutável. O cache usa identidade do backing, deslocamento inicial, PC e modo; no acerto, o bus revalida a faixa inteira. O adapter MMU valida permissões de execução, fronteiras de página e continuidade da tradução física.

Os blocos terminam em branch ou transferência de registradores múltiplos. Encodings genéricos ou instruções que exigem o passo preciso ficam fora do bloco e usam o loop existente. Buses sem contrato explícito de texto imutável (por exemplo, RAM gravável) continuam no caminho por instrução. A compilação usa fetch especulativo sem propagar ao estado guest um fault de instrução futura, e o adapter MMU preserva esse comportamento. Assim, a primeira versão evita precisar invalidar blocos após escrita guest, DMA ou sincronização de código, porque não aceita esse tipo de backing.

A API `Arm11Core::block_cache_stats()` expõe consultas, hits, misses, blocos/instruções compilados e fallbacks; `take_block_cache_stats()` permite medir intervalos sem reiniciar o núcleo. Testes verificam a contabilização básica. Ainda é necessário coletar benchmarks em jogos reais e medir o custo das consultas de faixa. Também faltam política de invalidação para futuras regiões dinâmicas e uma extensão de blocos para Thumb.

### 2. Interpretador intermediário (IR)

**Primeira camada implementada:** os blocos são baixados para um IR próprio (IrInstruction/IrOperation) antes da execução. O IR representa diretamente todas as famílias que o decode cache reconhece atualmente: ALU imediato e registrador com shift imediato, transferências LDR/STR byte/word, halfword imediato e por registrador, LDM/STM, MUL/MLA, multiplicações longas, halfword/DSP multiplies e branches com displacement/link pré-decodificados. A palavra A32 original fica apenas como metadado para diagnósticos de falhas; a operação já tipada não a redescodifica na execução. Somente encodings genéricos permanecem no nó explícito de compatibilidade.

A execução pelo IR está integrada tanto ao caminho normal quanto ao caminho com MMU. As condições ARM são convertidas para enum durante o lowering, em vez de serem decodificadas a cada execução. Como primeira simplificação conservadora, MOV/MVN imediatos sem atualização de flags são reduzidos a uma operação direta de carga de constante; formas com S-bit continuam no caminho ALU para preservar CPSR.

Os testes cobrem lowering de cada família e comparação diferencial entre o interpretador IR e o interpretador preciso, incluindo ALU, shift, condições, MOV/MVN, BL, acessos à memória e multiplicações. O teste de bloco também compara registradores, CPSR, PC e conteúdo da memória. **Validação pendente:** a CI desta ampliação está em execução; ainda não há resultado verde confirmado em todas as plataformas. Não há benchmark que comprove ganho de desempenho.

**Próxima etapa:** concluir os testes diferenciais em CI e corrigir divergências antes de ampliar as otimizações locais (propagação de constantes e simplificação de operações) para instruções aritméticas. Depois medir o IR no PC e Android; só então iniciar o JIT.

O IR deverá representar explicitamente:

- Leitura/escrita de registradores e atualização de flags.
- Acessos à memória e pontos de falha.
- Condições de execução, branches e saídas do bloco.
- Mudanças de modo, estado de instrução e retorno de exceção.

O interpretador IR deve permitir reduzir o custo de despacho e aplicar otimizações seguras, como simplificação de operações e propagação de constantes locais. Cada operação com efeitos colaterais permanece observável e comparável com o interpretador preciso.

### 3. JIT

O PPSSPP documenta a progressão interpretador → IR Interpreter → JIT baseado em IR; a implementação do Aceris deve seguir a mesma separação conceitual, sem importar os backends ou código do PPSSPP. O JIT só começa após o IR e o cache de blocos terem estabilidade e cobertura de testes. A implementação deverá ser específica por arquitetura hospedeira, sem tornar o restante do núcleo dependente de código nativo.

Requisitos mínimos:

- Gerenciamento explícito de memória executável e política W^X.
- Sincronização/flush de cache de instruções quando exigido pela plataforma.
- Saídas de bloco para exceções, interrupções, branches dinâmicos e instruções não suportadas.
- Invalidação de código nativo junto com o bloco guest correspondente.
- Limites de memória e política de descarte de código.
- Fallback automático ao IR/interpretador quando o JIT estiver desabilitado ou não disponível.

JIT não será habilitado por padrão enquanto não passar por testes diferenciais, estabilidade e benchmarks em cada plataforma.

## GPU e renderer

### Pré-decodificação do vertex shader PICA

**Primeira otimização implementada:** cada snapshot de programa PICA identifica uma vez o opcode, o formato da instrução, o índice do descritor e a configuração decodificada do descritor. A execução por vértice reutiliza os metadados em vez de repetir o decode do mesmo word e descritor. As pilhas de CALL/IF/LOOP também começam sem capacidade reservada e só alocam quando o programa realmente usa controle de fluxo.

O snapshot continua sendo reconstruído a partir dos registradores PICA quando o estado do programa é capturado; portanto, mudanças no código ou nos descritores geram uma nova visão coerente. Isso é uma cache de pré-decodificação no interpretador, não ainda um shader JIT, uma tradução para WGSL/SPIR-V ou uma cache persistente de shaders de hardware. Os testes de semântica existentes continuam sendo a referência e precisam passar em CI antes de considerar esta etapa validada.

### Backend acelerado existente

O crate `aceris-graphics` usa `wgpu` para criar uma surface host, enviar a imagem RGBA/BGRX já composta e apresentá-la por um pipeline de triângulo em tela cheia. Isso acelera a apresentação host e evita conversão extra de canais BGRX, mas **não substitui o rasterizador PICA**: comandos e renderização guest ainda dependem do caminho de software do núcleo.

O caminho host mantém fallback de CPU e seleção de backend por `ACERIS_GRAPHICS_BACKEND` (auto, opengl, vulkan, software).

### Cache persistente de pipelines host

O presenter agora tenta usar o pipeline cache de `wgpu` quando o adaptador fornece `PIPELINE_CACHE` e uma chave de cache válida:

- A chave é gerada a partir do adaptador, evitando compartilhar o mesmo arquivo entre GPUs incompatíveis.
- O arquivo fica em `.aceris/gpu_pipeline_cache/` no diretório de dados do Aceris.
- O cache só é carregado quando tem conteúdo não vazio e até 64 MiB; o descriptor do wgpu usa fallback para cache inválido.
- Os dados são gravados em arquivo temporário e renomeados quando o presenter é descartado.
- A persistência via API atual do wgpu é suportada em Vulkan. OpenGL/OpenGL ES e Metal continuam com o pipeline normal, sem depender desse arquivo.

Este arquivo contém dados de pipeline do host, não bytecode de shaders PICA nem um cache de programas gerados a partir dos comandos do jogo. A documentação do PPSSPP descreve uma cache por jogo que persiste identificadores de shaders, chaves de pipeline e SPIR-V; o Azahar documenta a cache de shaders em disco, JIT de shader e fator de resolução interno. No Aceris, uma cache PICA equivalente só fará sentido quando houver shaders/pipelines guest traduzidos para o backend GPU e uma identidade versionada que inclua estado de shader, versão do tradutor e perfil do driver. A criação de pipeline pode aproveitar resultados anteriores do driver, mas o efeito real precisa ser medido em cada dispositivo.


### Cache de tiles de textura PICA200 no caminho de software

A primeira camada de cache de textura PICA200 foi integrada ao `PicaFragmentRenderSession`:

- Decodifica um tile Morton 8×8 para RGBA8 uma única vez e reutiliza os texels entre fragments e draws.
- Abrange os formatos implementados pelo sampler, incluindo I4/A4 e ETC1/ETC1A4.
- Mantém no máximo 1024 tiles decodificados (até 256 KiB de pixels RGBA8, sem contar estruturas auxiliares).
- Cada escrita na memória física compartilhada avança uma revisão runtime; a cache compara identidade/revisão e descarta os tiles após escritas de CPU/DMA, liberação de FCRAM ou restauração de save state.
- A invalidação da primeira versão é global ao backing: é conservadora e coerente, mas pode descartar tiles por escritas sem relação com a textura.

Isso otimiza decodificação e leituras repetidas do sampler de software; **não transforma o renderer PICA em GPU rendering** e não há ainda ganho de FPS medido. A próxima etapa é instrumentar hits/misses, leituras físicas e tempo de rasterização, executar testes diferenciais de todos os formatos e só então avaliar invalidação por página.

### Estatísticas operacionais da cache de tiles PICA200

`System::pica_texture_cache_stats()` expõe contadores cumulativos da sessão de software: hits, misses, tiles decodificados, remoções por capacidade, invalidações por revisão de memória, bytes-fonte lidos pelo decodificador e tiles residentes. O painel Diagnóstico agora exibe um resumo desses contadores em desktop e Android quando a sessão está ativa; o log `ACERIS_TRACE_GPU=1` também inclui o snapshot em cada command list.

`physical_bytes_read` representa apenas os bytes-fonte solicitados para decodificações bem-sucedidas; não é tráfego total de GPU, nem medida de tempo ou FPS. Para demonstrar ganho, compare a mesma cena determinística com cache fria/quente, correlacione hits/misses e tempo de CPU/rasterização e compare os pixels com a referência. A invalidação continua global ao backing, por segurança. Revisões por página só devem ser introduzidas se os benchmarks mostrarem que escritas não relacionadas reduzem materialmente a taxa de acerto.

### Próxima etapa: rasterizador PICA acelerado

A migração do rasterizador não consiste em mover apenas a apresentação final para a GPU. Ela exige traduzir os estados e comandos PICA para pipelines, buffers, texturas e shaders do host. O trabalho deverá preservar o renderer de software como referência e fallback.

A implementação deve avançar por recursos verificáveis: desenho de geometria, viewport/scissor, depth/stencil, texturas e sampler, combinação de texturas, blending, fog e formatos de framebuffer. Precisão e diferenças por jogo devem ser testadas antes de ampliar o conjunto de recursos.

### Escala de resolução

A escala de resolução será uma opção separada do tamanho da janela e do escalonamento da imagem final. O seletor só deverá afetar os alvos internos de renderização quando o renderer oferecer suporte real a isso.

Pontos de projeto:

- Começar em 1x como padrão e avaliar níveis maiores apenas quando houver render targets redimensionáveis.
- Preservar coordenadas guest, proporções das duas telas, mapeamento de touch e leitura de framebuffer.
- Dimensionar buffers de cor, profundidade e intermediários em conjunto.
- Respeitar limites de GPU/memória e oferecer fallback para 1x.
- Não chamar aumento de resolução do host de “renderização interna em alta resolução”.

## Medição e critérios de aceite

Cada fase precisa registrar, no mínimo:

- Tempo de execução guest e frames por segundo em cenas repetíveis.
- Contadores de instruções por família e taxa de hit/miss do cache.
- Tempo de CPU para composição e tempo de apresentação GPU.
- Uso de memória dos caches e tempo de inicialização a frio/quente.
- Comparação de saída entre referência e caminho otimizado.

Uma otimização só será considerada concluída quando os testes de correção forem executados, os resultados forem comparáveis e os benchmarks mostrarem o efeito no PC e no Android.

## Referências de arquitetura consultadas

Estas referências servem para comparação de comportamento, camadas e critérios de projeto; não autorizam copiar código, shaders, assets ou testes:

- [PPSSPP — Developer tools / CPU Core](https://www.ppsspp.org/docs/development/developer-tools/): distinção entre interpretador por instrução, IR Interpreter, JIT e JIT baseado em IR.
- [PPSSPP — Shader compilation](https://github.com/hrydgard/ppsspp/blob/master/docs/shader-compilation.md): cache de shaders/pipelines por jogo e medição de inicialização fria/quente.
- [Azahar — core settings](https://github.com/azahar-emu/azahar/blob/master/src/citra_libretro/core_settings.cpp): separação de hardware shaders, shader JIT, cache em disco e resolução interna.
- [Azahar — Android default settings](https://github.com/azahar-emu/azahar/blob/master/src/android/app/src/main/jni/default_ini.h): persistência da cache de shaders e fator de resolução por configuração.

A arquitetura do Aceris continua própria e preserva o código existente em Rust. Novos componentes do backend podem usar a linguagem mais adequada. Regras pontuais portadas do Azahar são registradas em `docs/AZAHAR_PROVENANCE.md`; a cache `wgpu::PipelineCache` existente não deve ser apresentada como cache de shaders PICA.


## Thumb — comparação do despacho rápido com o caminho preciso (29/11/2026)

O Aceris possui cache de decodificação Thumb, execute_thumb_fast e ThumbBlockCache integrado em Arm11Core::run_fast. O cache de blocos Thumb atual tem 4096 entradas, até 32 operações por bloco e só compila trechos imutáveis certificados pelo bus; branches, memória e instruções genéricas seguem no fallback preciso.

O benchmark de componentes agora executa um laço Thumb idêntico por `step` e por `run_fast`:
- fixture de quatro instruções (MOVS, ADDS, CMP e branch de retorno) montada antes da medição;
- tempos de cada caminho medidos separadamente;
- exigência de que `run_fast` retire exatamente o orçamento e termine por `FastRunExit::Budget`;
- comparação integral dos registradores, CPSR e PC entre os dois caminhos;
- falha explícita do benchmark em caso de divergência.

O benchmark diferencial entre step e run_fast continua útil, mas agora deve medir também hits/misses do ThumbBlockCache e comparar o estado completo após o mesmo orçamento. O perfil sintético não inclui MMU, scheduler, interrupções ou conteúdo de jogo e não equivale a FPS de gameplay. O throughput real ainda precisa ser medido em PC e aparelho Android físico.


## Revisão do código executável — 09/12/2026

Esta revisão corrige descrições históricas que ficaram atrás do código:

- A32: block_cache.rs tem 4096 slots e blocos de até 16 instruções A32, condicionados a texto imutável e executável. O cache não é genérico para RAM mutável.
- Thumb: thumb_block_cache.rs tem 4096 slots e blocos de até 32 operações Thumb atualmente decodificadas. Operações de memória, branches e encodings genéricos continuam no caminho de compatibilidade.
- IR: IrInstruction / IrOperation já são a representação executada pelos blocos A32; não é apenas uma fase planejada. O IR e o interpretador preciso devem continuar sob testes diferenciais.
- MMU: existe caminho de execução em lote com tradução (run_fast_translated), preservando a validação de permissões/faults e fallback preciso.
- GPU: o wgpu apresenta frames LCD já compostos; isso ainda não é renderização PICA200 acelerada por shader host. O sampler de software possui agora cache limitado de tiles 8×8 com invalidação por revisão da memória física; ele reduz decodificações repetidas, mas continua no caminho de CPU e ainda precisa de benchmark.

### Próxima sequência técnica

1. Recuperar CI verde após a alteração de interpolação de ganho do DSP e correção de validação de caminhos; não avançar na GPU enquanto testes fundamentais estiverem vermelhos.
2. Adicionar cobertura diferencial para ThumbBlockCache em modo MMU quando o contrato de texto imutável puder ser validado sem propagar faults futuros.
3. Medir separadamente hit-rate e custo de revalidação de backing para caches A32 e Thumb; expandir blocos apenas se o benchmark integrado mostrar benefício.
4. Fechar o caminho DSP com testes de transição de ganho, fim de buffer, interrupções/status e comparação de saída por amostra. Não equiparar mix sintético à reprodução audível.
5. No PICA, priorizar testes de referência para rasterização, texturas e readback antes de tentar uma tradução host de pipeline.

Nenhum destes pontos declara ganho de desempenho de jogo sem benchmark integrado e repetível.


## Integração PICA/renderer — atualização de 18/12/2026

O Aceris já possui um percurso de software guest-driven que captura draw requests, executa VSH/GSH, aplica output map e clipping, executa TEV/texturas/iluminação/fog e rasteriza color/depth/stencil em memória física. Essa implementação continua sendo a referência de correção. Ela não é equivalente ao renderer acelerado de Azahar.

Transposições pequenas já integradas a partir do Azahar na revisão `9103e90217ea1ca7252dd03e2cc73d366fe0c91f`:
- VSH/GSH float-uniform index: campo de 7 bits e índice inválido não incrementa nem altera o banco de 96 uniforms.
- VSH output color: valor absoluto e saturação para [0, 1] antes da interpolação; o default externo continua sendo usado quando a semântica está ausente.

Os arquivos e licenças de origem, alterações e testes estão no ledger `docs/AZAHAR_PROVENANCE.md`. A CI das alterações ainda deve ser concluída; não há comparação com hardware PICA real nesta revisão.

### Próximo bloqueio: backend de renderização PICA acelerado

O próximo passo não é copiar isoladamente `gl_rasterizer.cpp` ou `vk_rasterizer.cpp`: esses arquivos dependem de PicaCore, MemorySystem, registros, shader cache e abstrações de GPU do Azahar. A integração Aceris precisa conectar o pacote backend-neutral `PicaRenderDrawPacket` a um executor host com contratos explícitos:

1. Capturar draw/target/state e referências físicas de vértices, índices, texturas e LUTs sem expor ponteiros do guest.
2. Traduzir VSH/fragment state e montar pipeline/shader host cacheável por chave completa de estado.
3. Fazer upload versionado de texturas/targets e invalidar após escritas CPU/DMA/GPU.
4. Sincronizar render targets host com a memória física guest nos pontos em que CPU, display transfer, LCD ou readback os observarem.
5. Manter fallback automático para o rasterizador software em recursos não traduzidos, drivers sem recursos e falhas de compilação.
6. Comparar pixels e estados guest em fixtures determinísticas; executar a matriz Windows/Linux/macOS e Android ARM64.

A aceleração não deve ser ativada por padrão enquanto leitura de volta, sincronização de memória e comparações de saída não estiverem estáveis. Resolver esses contratos primeiro reduz o risco de um ganho de FPS aparente acompanhado de corrupção gráfica ou incompatibilidade.

O GAS volumétrico também permanece pendente. O Azahar consultado usa um fallback transparente para esse modo; importar aquele fallback não completaria o efeito e não deve ser descrito como suporte GAS.

