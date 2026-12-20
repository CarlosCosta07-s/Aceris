# Compatibilidade de tabelas PICA200 — Aceris

Atualizado em 20/12/2026. Esta especificação descreve tabelas de registradores e seletores adicionados ou explicitados nesta revisão. Não afirma compatibilidade completa com a GPU física.

## Proveniência

A referência de software foi consultada no repositório [azahar-emu/azahar](https://github.com/azahar-emu/azahar), revisão `c621eafbf316699c55f4c9c0c689d4e49498d360` (25/11/2026; licença geral GPL-3.0). Os cabeçalhos dos arquivos PICA consultados indicam GPLv2-or-later:

- [regs_texturing.h](https://github.com/azahar-emu/azahar/blob/c621eafbf316699c55f4c9c0c689d4e49498d360/src/video_core/pica/regs_texturing.h)
- [sw_texturing.cpp](https://github.com/azahar-emu/azahar/blob/c621eafbf316699c55f4c9c0c689d4e49498d360/src/video_core/renderer_software/sw_texturing.cpp)
- [sw_rasterizer.cpp](https://github.com/azahar-emu/azahar/blob/c621eafbf316699c55f4c9c0c689d4e49498d360/src/video_core/renderer_software/sw_rasterizer.cpp)
- [regs_lighting.h](https://github.com/azahar-emu/azahar/blob/c621eafbf316699c55f4c9c0c689d4e49498d360/src/video_core/pica/regs_lighting.h)

Os comportamentos foram descritos em termos independentes e implementados em Rust com tipos, funções e testes próprios. Nenhuma linha de código, fixture, teste, shader, asset ou implementação foi incorporada. Os valores abaixo são contratos de seleção e precisam de validação em hardware.

## Tipo de textura (GPUREG_TEXUNITn_PARAM, bits 28–30)

| Valor | Nome | Política atual |
|---:|---|---|
| 0 | Texture2D | Aceito |
| 1 | TextureCube | UnsupportedType |
| 2 | Shadow2D | UnsupportedType |
| 3 | Projection2D | Aceito pelo decoder atual |
| 4 | ShadowCube | UnsupportedType |
| 5 | Disabled | UnsupportedType se a unidade estiver marcada como ativa |
| 6–7 | Reservado | Preservado como Reserved(6/7) |

O campo de tipo é consumido apenas pela unidade 0. As unidades 1 e 2 não reutilizam essa interpretação.

## Wrapping S/T (bits 12–14 e 8–10)

| Valor | Nome | Regra |
|---:|---|---|
| 0 | ClampToEdge | Limita pelos limites da textura |
| 1 | ClampToBorder | Coordenadas negativas ou além da extensão retornam border color |
| 2 | Repeat | Coordenada periódica |
| 3 | MirroredRepeat | Período de duas extensões, com segunda metade espelhada |
| 4 | ClampToEdge2 | Coordenada negativa repete; coordenada não negativa limita à borda |
| 5 | ClampToBorder2 | Coordenada negativa repete; coordenada não negativa fora da extensão usa border color |
| 6 | Repeat2 | Alias de Repeat |
| 7 | Repeat3 | Alias de Repeat |

Para os modos 4/5, a decisão é aplicada por eixo antes da leitura do texel. A filtragem linear consulta cada tap após essa classificação, permitindo que taps externos usem a cor de borda. O valor exatamente igual a 1.0 é tratado como borda nos modos 1/5 e como último texel nos modos clamp-to-edge.

**Confiança:** modos 0–3 também aparecem na documentação independente de registradores; modos 4–7 estão documentados na referência de software do Azahar e são evidência E2, não confirmação física. Seletores acima de 7 são rejeitados.

## Configuração de iluminação (GPUREG_LIGHTING_CONFIG0, bits 4–7)

Config7 usa o valor 8, não 7.

| Configuração | D0 | D1 | SP | FR | RR | RG | RB |
|---:|:---:|:---:|:---:|:---:|:---:|:---:|:---:|
| 0 | Sim | Não | Sim | Não | Sim | Não | Não |
| 1 | Não | Não | Sim | Sim | Sim | Não | Não |
| 2 | Sim | Sim | Não | Não | Sim | Não | Não |
| 3 | Sim | Sim | Não | Sim | Não | Não | Não |
| 4 | Sim | Sim | Sim | Não | Sim | Sim | Sim |
| 5 | Sim | Não | Sim | Sim | Sim | Sim | Sim |
| 6 | Sim | Sim | Sim | Sim | Sim | Não | Não |
| 8 | Sim | Sim | Sim | Sim | Sim | Sim | Sim |

Legenda: D0/D1 = Distribution 0/1; SP = Spotlight attenuation; FR = Fresnel; RR/RG/RB = Reflect Red/Green/Blue.

## Banco de 24 LUTs de iluminação

| Índice | Tabela |
|---:|---|
| 0 | Distribution 0 |
| 1 | Distribution 1 |
| 2 | Reservado |
| 3 | Fresnel |
| 4 | Reflect Blue |
| 5 | Reflect Green |
| 6 | Reflect Red |
| 7 | Reservado |
| 8–15 | Spotlight attenuation por luz |
| 16–23 | Distance attenuation por luz |

O Aceris já armazenava as 24 LUTs. Esta revisão nomeia os seletores e os intervalos por luz e testa a matriz de disponibilidade; ela não declara fórmulas de lighting, sombras ou todas as configurações validadas no hardware.

## Implementação Aceris

- Tipos e amostragem de textura: `crates/aceris-core/src/gpu/texture.rs`.
- Configuração de iluminação e matriz de samplers: `crates/aceris-core/src/gpu/lighting.rs`.
- Testes próprios nos mesmos módulos.
- Próximas lacunas: cube maps, shadow compare, geometry shader, gas, clipping, depth offset e comparação com console físico.


## Modo de operação de fragmento e mesclagem

### GPUREG_COLOR_OPERATION, bits 0–1

| Valor | Modo | Situação no Aceris |
|---:|---|---|
| 0 | Default | Implementado |
| 1 | Gas | Identificado; processamento Gas ainda não integrado ao fragment pipeline |
| 2 | Reservado | Rejeitado explicitamente |
| 3 | Shadow | Identificado; processamento Shadow ainda não integrado |

O Aceris expõe `PicaFragmentOperation::from_register` para nomear os quatro resultados, mas só executa `Default`. Isso evita confundir o reconhecimento do seletor com suporte ao algoritmo Gas/Shadow.

### GPUREG_BLEND_FUNC, bits 0–2 e 8–10

| Valor | Equação |
|---:|---|
| 0 | Add |
| 1 | Subtract |
| 2 | ReverseSubtract |
| 3 | Minimum |
| 4 | Maximum |
| 5–7 | Alias observado de Add |

O enum de referência Azahar lista as cinco equações primárias (0–4). A documentação independente 3dbrew observa que 5–7 parecem produzir o mesmo resultado que Add; por isso o Aceris preserva esses aliases e mantém o teste `observed_blend_equation_aliases_decode_as_add`. Essa evidência de alias é observacional, não uma enumeração formal dos valores.

### GPUREG_COLORBUFFER_FORMAT — ponto em aberto

O enum de referência Azahar inclui RGB8 (formato 1), além de RGBA8, RGB5A1, RGB565 e RGBA4. Entretanto, a descrição independente de registradores PICA interno consultada documenta somente pixel-size 0 (16-bit) e 2 (32-bit), e formatos 0, 2, 3 e 4; RGB8 não aparece nessa tabela interna. A página de registradores externos lista RGB8 para o controlador de display, o que não prova que o framebuffer PICA interno use o mesmo seletor.

O Aceris continua aceitando apenas as combinações internas documentadas. Não foi atribuído um valor especulativo de pixel-size para RGB8. A implementação desse formato deve aguardar uma confirmação independente do layout do registrador ou uma captura em hardware.


## Filtros da unidade procedural — GPUREG_TEXUNIT3_PROCTEX4

| Valor | Seletor | Aceris |
|---:|---|---|
| 0 | Nearest | Nearest na LUT do nível 0 |
| 1 | Linear | Linear na LUT do nível 0 |
| 2 | NearestMipmapNearest | Filtro nearest do nível 0; seleção de mip pendente |
| 3 | LinearMipmapNearest | Filtro linear do nível 0; seleção de mip pendente |
| 4 | NearestMipmapLinear | Filtro nearest do nível 0; seleção de mip pendente |
| 5 | LinearMipmapLinear | Filtro linear do nível 0; seleção de mip pendente |
| 6–7 | Reservado | Rejeitado explicitamente |

O código software de referência do Azahar também contém uma observação TODO para implementar mipmapping nessa unidade; no caminho presente, ele agrupa os quatro seletores mipmap pela filtragem nearest/linear da LUT de cor. O Aceris reconhece e executa essa mesma filtragem intranível no nível 0, mas ainda não escolhe níveis por LOD, não aplica os offsets 1–3 e não considera min/max LOD ou bias superior para selecionar mip levels. Portanto, não se deve anunciar mipmapping procedural completo.


## SVCs ARM11 já implementados — identificadores nomeados (26/11/2026)

| ID | SVC | Aceris |
|---:|---|---|
| 0x21 | CreateAddressArbiter | Handler integrado |
| 0x22 | ArbitrateAddress | Handler integrado |
| 0x2A | GetSystemInfo | Handler integrado; valores suportados são limitados ao perfil modelado |
| 0x52 | InvalidateProcessDataCache | Handler integrado |
| 0x53 | StoreProcessDataCache | Handler integrado |
| 0x54 | FlushProcessDataCache | Handler integrado |

Esses handlers já existiam no session dispatcher; esta revisão remove literais numéricos do caminho de dispatch, concentra os IDs em `session/svc.rs` e adiciona regressão para a tabela. O fato de um ID estar nomeado e encaminhado não significa que todas as variantes, tipos de informação ou semânticas de cache estejam verificadas em hardware.


## Fog/Gas mode selector — GPUREG_TEXENV_UPDATE_BUFFER bits 0–2

| Valor | Modo | Estado no Aceris |
|---:|---|---|
| 0 | Disabled | Implementado |
| 1 | Linear fog | Implementado |
| 2–4 | Reservado | Rejeitado explicitamente |
| 5 | Fog por LUT | Implementado |
| 6 | Reservado | Rejeitado explicitamente |
| 7 | Gas | Reconhecido; estágio Gas ainda não executado no fragment pipeline |

PicaFogMode agora nomeia os oito valores possíveis do campo de três bits. A decodificação do modo 7 não implica rasterização Gas. O snapshot PicaGasState já lê os registradores Gas e os seletores de densidade/entrada da LUT, mas a operação de fragmento Gas permanece desativada.

## Formato de framebuffer — tabela de seletores de três bits

| Seletor | Formato nomeado | Estado |
|---:|---|---|
| 0 | RGBA8 | Suportado com pixel-size 2 |
| 1 | RGB8 | Nomeado; combinação interna de pixel-size não confirmada |
| 2 | RGB5A1 | Suportado com pixel-size 0 |
| 3 | RGB565 | Suportado com pixel-size 0 |
| 4 | RGBA4 | Suportado com pixel-size 0 |
| 5–7 | Reservado | Rejeitado explicitamente |

PicaColorBufferFormatSelector representa o campo de formato independentemente do campo pixel-size. Isso permite preservar o código RGB8 observado no enum do Azahar sem habilitar uma combinação que a tabela independente de registradores PICA interno não confirma. PicaColorBufferFormat continua representando somente os formatos que o backend consegue codificar e armazenar corretamente.


## Parâmetros de sombra — GPUREG_FRAGOP_SHADOW (0x130)

| Bits | Campo | Formato |
|---:|---|---|
| 0–15 | Soma da escala de penumbra e do bias | float1.5.10 |
| 16–31 | Escala de penumbra com sinal invertido | float1.5.10 |

O Aceris expõe os dois campos por meio de PicaShadowState e preserva os valores brutos de 16 bits. A captura do estado não equivale ao processamento Shadow: o seletor 3 de GPUREG_COLOR_OPERATION continua sem integração no fragment pipeline.


## Plano de clipping do fragment shader — GPUREG_FRAGOP_CLIP (0x047)

| Registrador | Campo | Codificação |
|---|---|---|
| 0x047 | bit 0 habilita o plano | booleano |
| 0x048 | coeficiente 0 | float1.7.16 |
| 0x049 | coeficiente 1 | float1.7.16 |
| 0x04A | coeficiente 2 | float1.7.16 |
| 0x04B | coeficiente 3 | float1.7.16 |

PicaClipPlaneState preserva os quatro valores brutos e também os decodifica como float24. Quando o bit 0 está ativo, os renderizadores de referência e de fragmentos aplicam o plano depois dos sete planos do volume homogêneo. A distância usa os quatro componentes da posição de clipping e os coeficientes do convidado; uma pequena tolerância numérica de 1e-8 evita cortes causados por ruído de ponto flutuante. Os novos vértices interpolam posição e atributos/varyings antes da triangulação em leque.

A sequência e os campos foram comparados com a referência de rasterização por software do Azahar (src/video_core/renderer_software/sw_rasterizer.cpp) e com clip_enable/clip_coef em src/video_core/pica/regs_rasterizer.h. A implementação Aceris foi escrita independentemente em Rust; nenhum código C++, shader, fixture ou teste do Azahar foi incorporado.

**Limites:** esta etapa melhora a cobertura do clipping, mas não afirma aritmética float24 bit a bit nem equivalência comprovada em hardware físico. Os testes de regressão verificam geometria e interpolação no modelo f32 do Aceris.


## Transformação de profundidade e modo Z/W

| Registrador | Campos | Contrato | Estado no Aceris |
|---|---|---|---|
| `0x04C` `GPUREG_DEPTHMAP_TRANSFORM_ENABLE` | bit 0 | Habilita a transformação de profundidade | Implementado; quando desabilitado, ignora os registradores de escala e offset |
| `0x04D` `GPUREG_DEPTHMAP_SCALE` | float24 | Escala de `z/w` | Aplicada somente quando `0x04C.bit0 = 1` |
| `0x04E` `GPUREG_DEPTHMAP_OFFSET` | float24 | Offset após a escala | Aplicado somente quando `0x04C.bit0 = 1` |
| `0x06D` `GPUREG_DEPTHMAP_MODE` | bit 0 | 0 = W-buffer; 1 = Z-buffer | Implementado separadamente do enable da transformação |

Quando a transformação está desabilitada, a regra documentada é `depth = -z/w`; o modelo usa escala efetiva `-1.0` e offset `0.0`. O modo W aplica depois o fator de `w` do espaço de clip, enquanto o modo Z mantém o valor transformado. O nome legado `REG_DEPTHMAP_ENABLE` permanece como alias de compatibilidade para o seletor Z/W em `0x06D`; o registrador de enable real é `REG_DEPTHMAP_TRANSFORM_ENABLE` em `0x04C`.


## Geometry Shader e Primitive Engine — decodificação inicial

O mapa do Azahar distingue os registradores do Primitive Engine: `0x229` (`use_gs`) ativa o Geometry Shader quando os dois bits baixos valem 2, enquanto o bit 31 do mesmo registrador seleciona o fluxo de primitivas variáveis; `0x244` seleciona a configuração compartilhada ou exclusiva do shader unit 3; `0x24A` informa a quantidade de atributos produzidos pelo vertex shader; `0x252` escolhe o buffer de entrada (`Point=0`, `VariablePrimitive=1`, `FixedPrimitive=2`); `0x254` guarda o contador principal do modo variável; e `0x25E` seleciona a topologia de saída. O endereço `0x253` é padding/reservado na estrutura do Azahar, não um registrador de configuração. A configuração independente do GSH fica em `0x289–0x28E`: número de atributos de entrada, ponto de entrada, permutação, máscara de saída e finalização do upload. <Cite refs={["turn896277view1","turn732465view1","turn896277view2"]}/>

O Aceris expõe os campos tipados em `PicaGeometryStageState` e `PicaGeometryShaderConfig`, resolve a permutação para `v0–v15` e mantém buffers separados quando o shader unit é exclusivo. Quando `use_gs=No` e o bit de exclusividade em `0x244` está limpo, os uploads VSH de código, descriptors e uniforms são espelhados no estado GSH; o snapshot compartilhado lê a janela VSH de entrada, permutação, entry point, máscara, booleanos e inteiros. Ao ativar o modo exclusivo, a fonte volta aos registradores GSH dedicados. O executor de draws geométricos exige `use_gs=2`. No modo `GSMode::Point`, executa o VSH, agrupa os atributos de saída conforme o buffer do GSH e alimenta `v0–v15`. No modo `GSMode::FixedPrimitive`, exige `input_to_uniform=1`, confere o stride e copia os atributos do VSH para a faixa `c[start_index..]` definida em `0x252`. No modo `GSMode::VariablePrimitive`, exige draw indexado e o bit 31 de `USE_GS`: o primeiro índice de cada grupo é o número de vértices, esse número é gravado em `c0`, e a sequência de índices seguinte é carregada em `c1+`. Os primeiros `0x254 + 1` vértices armazenam todos os outputs do VSH; os restantes armazenam somente o primeiro output. Os três caminhos interpretam `SETEMIT/EMIT`, preservam os dois bancos de saída e devolvem triângulos com a máscara de saída aplicada.

**Limites atuais:** os caminhos ponto, fixo e variável estão integrados ao pipeline de desenho e ao mapa de saída compartilhado. O modo variável trata o marcador de contagem e limita o buffer a `c1–c95`; os modos fixo/variável usam constantes dinâmicas em f32, não uma reprodução bit a bit do float24 físico. A subdivisão do Geometry Shader, os demais formatos de entrada incomuns e a equivalência comprovada em hardware ainda não estão concluídos.

A arquitetura de referência do Azahar separa o buffer de entrada do GS, a configuração do banco de saída e a emissão dos vértices ao primitive assembler. O Aceris utilizará esse comportamento como referência, com implementação própria em Rust; nenhum fonte C++ do Azahar foi incorporado. <Cite refs={["turn905236search6","turn905236search3"]}/>


## Unidades de textura realmente utilizadas (20/12/2026)

A política do Azahar-RF no commit `1fcb439caad6d51df6940893b5ad76e83f435228` identifica as unidades PICA 0–2 referenciadas pelos operandos ativos do TEV e pelos seletores de bump/shadow da iluminação. O Aceris agora possui uma implementação Rust independente dessa política em `gpu/texture_usage.rs`, integrada ao pipeline de fragmentos. O pipeline decodifica somente as unidades efetivamente amostradas e trata as demais como desabilitadas para aquele draw, ainda que seus bits de enable permaneçam ligados.

A contagem respeita a operação: Replace consome um source; Modulate, Add, AddSigned, Subtract e Dot3 consomem dois; Interpolate, MultiplyThenAdd e AddThenMultiply consomem três. A unidade procedural 3 permanece no caminho específico de ProcTex. Isso evita leituras falsas de framebuffer, erros por descritores obsoletos e trabalho de amostragem que não altera o resultado do TEV.

**Limite:** essa alteração otimiza e corrige a seleção das fontes de textura no caminho de software atual; ela não implementa, por si só, o renderer Vulkan/OpenGL completo do Azahar nem garante compatibilidade geral de jogos.