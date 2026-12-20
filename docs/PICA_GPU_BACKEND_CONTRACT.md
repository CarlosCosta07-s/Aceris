# Contrato para integração do vertex shader PICA200 ao backend GPU

**Atualização em 20/12/2026:** o executor PICA VSH também pode ser habilitado experimentalmente no Android. Durante uma sessão de jogo, o frontend lê `.aceris/pica_vertex_compute.cfg`; somente a configuração `enabled=true` instala o executor criado a partir do mesmo `Device/Queue` do presenter Android. O padrão continua sendo CPU. O template mantém os handles wgpu e cria um executor/cache novo por sessão; pausa, troca/perda de janela, fechamento do jogo ou perda do presenter removem a injeção. Se o presenter não existir ou a configuração estiver ausente/inválida, o caminho CPU permanece ativo. O primeiro frame que inicializa o presenter ainda é executado pela CPU, e o compute continua fazendo readback síncrono por draw. Isto não acelera a rasterização de fragmentos nem representa um backend GPU completo.

Exemplo de configuração explícita (criar manualmente em `.aceris/pica_vertex_compute.cfg`):

```ini
enabled=true
```


**Estado em 19/12/2026:** contrato de preparação de entradas implementado no core e estágio compute PICA experimental executável no backend gráfico. O readback já pode ser convertido, por API explícita, em `PicaFragmentDraw` usando o output map capturado. A execução ainda não está ligada automaticamente à sessão principal; clipping, rasterização, texturas/TEV, depth e blending continuam no backend CPU.

## Objetivo e separação de responsabilidades

O núcleo deve continuar descrevendo hardware convidado e snapshots independentes da API gráfica. O crate `aceris-graphics` é responsável por selecionar dispositivo, criar buffers/pipelines wgpu, submeter trabalho e compor o LCD. Não adicionar dependência `wgpu` a `aceris-core`.

A apresentação atual do frame final pelo wgpu não equivale a rasterização PICA acelerada. O executor CPU continua sendo a referência de compatibilidade e fallback.

## Preparação dos inputs no core

A API atual é:

```rust
Pica200::fetch_draw_vertex_shader_inputs(
    request,
    memory,
    resolved_physical_byte_base,
) -> Result<PicaDrawVertexInputBatch, PicaDrawExecError>
```

O endereço recebido é um endereço físico já resolvido pelo caminho de memória GPU do Aceris. Não é ponteiro host nem deve ser usado diretamente para mapear memória da GPU sem uma cópia/upload controlado.

O lote contém:

- `vertices()`: vértices fonte distintos, com `source_index()` e a faixa interna de registros preenchidos.
- `input_registers(vertex_index)`: pares `shader_register` + `[f32; 4]` para os registradores efetivamente preenchidos naquele vértice.
- `triangles()`: índices para a lista deduplicada de vértices; a ordem e a orientação montadas pelo modo PICA são preservadas.

Os registros são apresentados em ordem crescente de número de shader register. Um consumidor reconstrói o vetor de 16 entradas zerando o array primeiro e copiando cada par para seu slot. Não inventar valores para registradores sem binding.

### Regras de conversão

O lote é capturado depois de:

1. buscar índices (quando o draw é indexado) e aplicar o offset de vértice assinado;
2. buscar e converter os atributos de vertex conforme os formatos PICA;
3. resolver fixed attributes;
4. aplicar a permutação de atributos para v0-v15;
5. expandir componentes não fornecidos pelo formato para `(0, 0, 0, 1)`.

A conversão numérica atual não aplica normalização automática a inteiros. O backend deve consumir os vec4 já resolvidos; não pode reinterpretar os valores como bytes ou repetir a conversão.

Índices repetidos são deduplicados e triângulos apontam para a mesma entrada do lote. Isso é necessário para preservar a semântica do vertex cache modelado pelo executor CPU.

## Escopo atual e exclusões

A captura genérica atende triangle list, triangle strip e triangle fan sem geometry shader. Ela retorna `GeometryShaderInputBatchUnsupported` para GeometryPrimitive.

GeometryPrimitive não pode ser tratado como triângulo comum. Os modos point/fixed/variable do GSH têm regras diferentes para agrupamento de saídas VSH, buffers, marcadores de primitivas e constantes de entrada. Um futuro `PicaGeometryInputBatch` precisa representar essas regras separadamente e conservar a ordem guest.

A chamada lê o layout/permutação de entrada dos registradores vivos no momento da captura. Portanto, o frontend deve capturar antes que a execução de comandos seguintes sobrescreva esses registradores. O request de draw captura apenas os campos de trigger/índice/contagem/offset documentados no próprio tipo.

Para draws sem GSH, `PicaRenderDrawPacket::capture` conserva esse lote em `vertex_shader_inputs()` e calcula `shaded_draw` executando `PicaDrawVertexInputBatch::shade_reference` sobre o mesmo snapshot. `capture_for_vertex_compute` conserva as mesmas entradas e a topologia, sem executar o VSH CPU; seus outputs placeholder não podem ser enviados diretamente ao rasterizador. GeometryPrimitive retorna `None` para o lote genérico e continua exigindo o protocolo VSH→GSH separado.

## Estágio compute PICA implementado; integração ao renderer pendente

O método `PicaVertexShaderProgram::to_wgsl_shared()` fornece atualmente um helper `pica_vertex(inputs, constants)`, não um entry point de pipeline. A estrutura `PicaShaderConstants` contém a bank de 96 vec4 float e a máscara de uniforms booleanos.

O lowering conhecido suporta operações aritméticas implementadas, MOVA/a0/a1, CMP, IFU/IFC estruturados, CALL/CALLC/CALLU acíclicos até quatro níveis e JMPC/JMPU para frente dentro da região estruturada. Não traduz ainda LOOP, BREAK/BREAKC, saltos para trás, fluxo GSH, EMIT/SETEMIT ou chamadas recursivas. Esses casos devem continuar no caminho CPU; não aceitar silenciosamente um shader parcialmente traduzido.

O executor também calcula o número de workgroups antes da submissão e rejeita dimensões acima de `device.limits().max_compute_workgroups_per_dimension` com `DispatchWorkgroupLimitExceeded`; testes unitários cobrem o limite de 64 vértices por workgroup e a rejeição de 65 vértices quando há espaço para apenas um workgroup. O estágio compute está em `crates/aceris-graphics/src/pica_vertex_compute.rs`. `build_pica_vertex_compute_wgsl(program, shader_entrypoint)` compõe o helper traduzido com um entry point `@compute`; o core oferece `to_wgsl_at_entrypoint` para lowerings não-zero sem confundir subrotinas anteriores com o começo do programa. Um shader vazio preserva `MissingEndInstruction`, enquanto índices de entrada fora do buffer retornam `InvalidEntrypoint`. `PicaVertexComputePipeline` mantém código/descritores e entrypoint na identidade do pipeline. `execute` serializa ranges, cinco palavras u32 por input register e os 96 uniforms/boolean mask, despacha o batch e devolve um readback com 16 vec4 por vértice. Naga valida o WGSL completo; os testes comparam GPU/CPU para MOV v0, MOV c0 e IFU b3 verdadeiro/falso quando há adapter fallback. `PicaVertexComputePipelineCache` mantém até 128 variantes por dispositivo com política FIFO; a chave é `PicaShaderProgramKey + shader_entrypoint`, excluindo constantes de runtime. `get_or_create` e `get_or_create_for_packet` reutilizam pipelines, e `execute_packet` despacha a partir de `PicaRenderDrawPacket`. A cache é por dispositivo wgpu; não compartilhar instâncias entre devices. A camada gráfica implementa `PicaVertexComputeExecutor`, que usa o mesmo `Device`/`Queue` do presenter desktop quando instalado e executa `read_shaded_draw` para retornar as saídas VSH ao contrato neutro `PicaVertexShaderExecutor` do core. `System::set_pica_vertex_shader_executor` injeta esse backend no caminho GSP `ProcessCommandList`; `PicaFragmentRenderSession::execute_command_list_with_vertex_shader_executor` chama o backend, verifica quantidade de vértices, source indices e triângulos, faz output-map e rasterização de fragmentos CPU. Se a tradução/dispatch/readback falhar ou o resultado violar o contrato, a sessão executa `shade_reference` na CPU e continua. GeometryPrimitive/GSH permanece no caminho CPU. No frontend desktop a injeção é opt-in com `ACERIS_PICA_VERTEX_COMPUTE=1`; sem presenter wgpu, o core mantém CPU. Android ainda compila a implementação comum, mas não injeta o executor nesse estágio. O readback usa map/poll síncrono por draw, portanto o caminho é para integração e paridade inicial, não para desempenho; o próximo passo é manter os outputs na GPU e remover o readback por draw.

A cache recebe `PicaRenderDrawPacket` por `get_or_create_for_packet`/`execute_packet`. `read_shaded_draw` associa os outputs recuperados à topologia e aos índices fonte do packet. `PicaVertexComputeExecutor` implementa o contrato neutro `PicaVertexShaderExecutor`; o `System` passa esse backend ao dispatcher da sessão PICA no caminho GSP `ProcessCommandList`. `PicaFragmentRenderSession` valida os resultados, aplica `PicaVertexOutputMap` e prepara o `PicaFragmentDraw`; em falha de tradução/dispatch/readback ou quebra do contrato, ele roda o vertex shader CPU e mantém o restante do draw. A integração desktop compartilha o Device/Queue do presenter e é ativada somente por `ACERIS_PICA_VERTEX_COMPUTE=1`. O readback é síncrono e bloqueia por draw; Android não injeta o executor ainda. Os testes headless existentes ainda verificam o layout de 96 vetores uniformes, máscara booleana e paridade GPU-vs-CPU para MOV v0, MOV c0 e IFU b3 verdadeiro/falso quando há adapter fallback; também comparam a conversão GPU para `PicaFragmentDraw` com a referência CPU. Novos testes unitários validam rejeição de quantidade, source indices e topologia divergentes no contrato backend. A política FIFO de eviction ainda não foi exercitada com 129 pipelines reais em um adapter. O resultado é integração experimental do VSH, não aceleração completa do renderer: clipping, GSH, texturas/TEV, fragment, depth e blending permanecem CPU.

O restante do backend ainda precisa definir e testar:

- comparar mais opcodes, branches e combinações de uniformes entre GPU e CPU; o caminho compute foi escolhido para o estágio experimental, mas ainda não produz diretamente vértices de rasterização;
- testar cache hit/miss/eviction com pipelines reais e adapter disponível, incluindo vários pacotes e atualização de constantes;
- substituir o readback síncrono por buffers GPU-resident e sincronização assíncrona/batched, sem criar um stall por draw;
- integrar GSH com seu protocolo próprio, clipping, viewport, depth, topologia e rasterização;
- ligar fragment/TEV, texturas, LUTs, render targets guest e sincronização com CPU/DMA;
- validar limites de buffer e de dispatch para draws grandes;
- manter o resultado na GPU entre estágios e evitar readback por draw/quadro no caminho de produção;
- adicionar validação visual/paridade end-to-end em draws representativos no desktop e testar o fallback em Android ARM64.

Não mover objetos wgpu para o core. O backend deve receber snapshots e buffers portáveis; ownership, alinhamento, ciclo de vida e sincronização das alocações GPU ficam no lado gráfico.

## Critérios de aceitação

1. Naga faz parse e valida o WGSL completo gerado, incluindo o wrapper e o layout de recursos.
2. Uma execução headless do pipeline funciona em um backend de CI sem GPU física.
3. Para shaders no subconjunto traduzido, os 16 outputs por vértice são comparados contra `Pica200::shade_draw`; diferenças têm testes por opcode, constantes, fluxo e casos de borda.
4. Output map, transformações e rasterização são integrados em etapas separadas, com imagens de referência produzidas pelo renderer CPU.
5. O mesmo conjunto de testes de fronteira passa em desktop e Android ARM64; validação em aparelho físico e jogos comerciais deve ser registrada separadamente.

Até que esses critérios sejam cumpridos, a feature deve ser descrita como preparação de dados/experimento WGSL, não como renderização PICA acelerada.
