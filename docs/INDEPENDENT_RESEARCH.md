# Pesquisa técnica independente

> **Política vigente do mantenedor — 08/12/2026:** todo o Aceris deve ser implementado em Rust. A autorização de 08/12 permite transcrever e adaptar código do Azahar para Rust quando necessário para completar subsistemas, respeitando a licença específica de cada arquivo, preservando avisos e registrando commit/caminho/testes em `docs/AZAHAR_PROVENANCE.md`. Esta regra substitui a restrição de cópia registrada em 04/12. Consulte [REGRAS_PARA_IA.md](REGRAS_PARA_IA.md).

## 1. Objetivo

Acelerar o Aceris usando especificações públicas, documentação de hardware, descrições independentes de formatos e protocolos, testes próprios e comportamento observável. Quando a autorização vigente permitir transposição de código de referência, o resultado deve ser um port Rust pequeno, integrado, atribuído e testável; nos demais casos, implementar a semântica de forma independente.

Azahar é a referência principal. O Aceris permanece 100% Rust; trechos autorizados podem ser transcritos/adaptados para Rust com proveniência e licenças preservadas.

## 2. Política atual de consulta e implementação

- Use o Azahar como referência principal para inventariar capacidades, comandos, opções, registradores, formatos, valores, estados e comportamentos do Nintendo 3DS que estejam ausentes ou incompletos no Aceris.
- É permitido reproduzir funcionalidades e semânticas relacionadas ao 3DS. A implementação do Aceris deve ser escrita em Rust.
- A regra de não copiar código foi substituída em 08/12/2026 pela autorização específica para transcrever/adaptar Azahar. Portes devem ser incrementais, em Rust, com cabeçalho DERIVED FROM AZAHAR, commit upstream fixado, licença do arquivo auditada e registro no ledger. Outros componentes/terceiros continuam sujeitos à licença e autorização aplicáveis.
- Estratégias de otimização podem ser estudadas e aplicadas como padrões gerais; o código e a implementação concreta devem ser independentes e o ganho deve ser medido no Aceris.
- Registre o projeto, a revisão, o caminho consultado e a licença declarada no arquivo. A raiz do Azahar declara GPL-3.0; arquivos individuais podem indicar outra licença, como GPL-2.0.
- Diferencie comportamento de hardware do 3DS de escolhas próprias do Azahar, como opções de interface, backend e conveniência.
- Cruze conclusões relevantes com documentação técnica do 3DS, testes próprios e, quando possível, hardware legítimo. Uma implementação de referência ajuda a formular hipóteses, mas não prova sozinha a precisão em hardware.
- Marque explicitamente o que foi implementado, testado sinteticamente, exercitado por um guest real ou confirmado em hardware.

## 3. Processo de pesquisa

Cada tarefa técnica deve seguir esta sequência:

1. **Definir a pergunta:** formular um comportamento observável e delimitado, evitando objetivos vagos como “melhorar a GPU”.
2. **Localizar fontes:** priorizar documentação oficial/independente; ao transpor Azahar, verificar o cabeçalho/licença do arquivo e fixar o SHA upstream antes da edição. Wikis de engenharia reversa devem ser identificadas como fontes não oficiais.
3. **Registrar evidências:** anotar a afirmação, a URL, o tipo de fonte, a data de consulta, o nível de confiança e eventuais divergências.
4. **Escrever o contrato:** descrever entradas, saídas, estados, erros, efeitos colaterais, ordenação e limites de memória a partir do comportamento observado, sem copiar código-fonte.
5. **Derivar testes próprios:** construir casos pequenos e determinísticos diretamente do contrato. Para cada caso, registrar os bytes/valores de entrada e o resultado esperado.
6. **Implementar separadamente:** escrever a implementação Aceris em Rust, reproduzindo a funcionalidade do 3DS sem copiar o código-fonte consultado.
7. **Validar em camadas:** testes unitários, integração no caminho real do guest, CI multiplataforma e, quando possível, comparação com comportamento em hardware legítimo.
8. **Atualizar o estado:** marcar cada afirmação como documentada, inferida, testada sinteticamente ou confirmada externamente. Uma etapa não se torna compatível apenas por compilar.

## 3.1 Registro de fontes independentes

Registre título, autoria, URL, data, tipo de fonte, pergunta técnica, conclusão, nível de confiança e testes Aceris que confirmam ou contestam a interpretação. Para código consultado, registre também repositório, commit, caminho, licença do projeto e do arquivo, e a conclusão técnica obtida. Não copie trechos de código.

## 4. Níveis de evidência

| Nível | Significado | Como registrar |
|---|---|---|
| E1 — especificação | Manual oficial ou documento do fabricante descreve o comportamento | Referência primária e revisão aplicável |
| E2 — documentação independente | Documentação técnica pública consistente, mas não oficial | Identificar o autor e a natureza não oficial |
| E3 — teste próprio | Resultado reproduzível obtido por teste Aceris independente | Código do teste, entrada e saída esperada |
| E4 — observação externa | Resultado visível em hardware ou superfície de software permitida | Ambiente, versão, passos e captura/log |
| H — hipótese | Inferência ainda não corroborada | Não implementar como fato; criar teste discriminante |

A concordância entre duas páginas que repetem a mesma fonte original não equivale a duas confirmações independentes. Divergências devem permanecer registradas até serem resolvidas.

## 5. Ficha obrigatória por subsistema

Antes de uma alteração funcional de maior risco, registrar:

- **Pergunta técnica:** qual comportamento precisa ser entendido?
- **Escopo:** quais módulos e interfaces do Aceris serão afetados?
- **Fontes:** documentos, revisões, datas e níveis E1–H.
- **Contrato:** formato dos dados, sequência de operações, estados e erros.
- **Invariantes:** o que nunca pode acontecer, inclusive em falhas parciais?
- **Testes:** casos normais, limites, entradas inválidas e regressões.
- **Integração:** qual caminho do guest deve consumir o comportamento?
- **Limitações:** o que continuará sem suporte após a mudança?
- **Verificação:** comandos executados e resultado real de CI/hardware.

## 6. Primeiras conclusões documentais

### 6.1 ARM11

O ARM11 MPCore implementa ARMv6/ARMv6K e executa os conjuntos A32 e Thumb. O Aceris deve seguir a arquitetura e a implementação ARM11 documentadas; não deve presumir instruções ARMv7 ou Thumb-2 só porque são comuns em processadores posteriores.

Referências:
- [ARM11 MPCore Processor Technical Reference Manual — DDI 0360](https://documentation-service.arm.com/static/5e8e1cd9fd977155116a4a7a)
- [ARM1176JZF-S Technical Reference Manual — DDI 0301](https://documentation-service.arm.com/static/5e8e294efd977155116a6ca3)

### 6.2 3DSX e imagens de título

O parser SMDH do Aceris foi implementado de forma independente em Rust. Ele valida o magic e o tamanho fixo, lê os 16 registros UTF-16, expõe os campos de região/flags e converte os ícones RGB565 24×24 e 48×48 em RGBA8, desfazendo o tiling 8×8 em ordem Morton. O leitor 3DSX usa os offsets já validados do cabeçalho estendido para recuperar esse bloco opcional. O cache da biblioteca carrega o ícone 48×48 de um arquivo lateral `.smdh` ou do bloco embutido em `.3dsx`. Para `.3ds`/`.cci` com NCCH `NoCrypto`, abre a partição primária, verifica o superbloco ExeFS e o hash SHA-256 do arquivo `icon`, e só então decodifica o SMDH padrão RGB565; a renderização usa os pixels já decodificados sem leitura de disco por quadro. CIA, NCCH criptografado, variantes SMDH não RGB565 e validação com imagens comerciais/homebrew externas reais continuam fora do escopo desta etapa.

A especificação pública consultada descreve SMDH como um bloco de 0x36C0 bytes, com 16 registros de título de 0x200 bytes, configuração em 0x2008 e ícones a partir de 0x2040. Os ícones padrão RGB565 são organizados em tiles 8×8, com pixels em ordem Morton e tiles em ordem de linha. O Aceris implementa somente esse formato observado e mantém os textos no índice original de idioma, sem presumir que um índice não confirmado corresponda ao idioma do sistema operacional.

- [SMDH — 3dbrew](https://www.3dbrew.org/wiki/SMDH) — formato, estrutura dos registros e ícones, consultado em 28/11/2026.
- [Format:SMDH — ReverseEngineering.wiki](https://reverseengineering.wiki/index.php/Format%3ASMDH) — tamanho e distribuição dos registros e campos de configuração, consultado em 28/11/2026.
- [Format:ExeFS (3DS) — ReverseEngineering.wiki](https://reverseengineering.wiki/index.php/Format%3AExeFS_%283DS%29) — contexto do arquivo icon dentro do ExeFS, consultado em 28/11/2026.

O 3DSX tem cabeçalho, segmentos Code/ROData/Data, tabelas de relocation e, opcionalmente, metadados SMDH/RomFS. O carregador precisa validar limites e relocations antes de instalar mapeamentos. Para títulos comerciais, NCCH/CXI descreve o contêiner executável, enquanto CIA e NCSD/CCI são camadas de empacotamento distintas. Hashes, flags de criptografia, extended header, ExeFS e descompressão precisam ser tratados como etapas separadas e verificáveis.

Referências:
- [3DSX Format — 3dbrew](https://www.3dbrew.org/wiki/3DSX_Format)
- [Homebrew Launcher — explicação pública do formato 3DSX](https://smealum.github.io/3ds/)
- [NCCH — 3dbrew](https://www.3dbrew.org/wiki/NCCH)
- [CIA — 3dbrew](https://www.3dbrew.org/wiki/CIA)

### 6.3 IPC, GSP e memória compartilhada

IPC e Shared Memory são mecanismos complementares: mensagens transportam solicitações e handles; blocos compartilhados carregam dados maiores e filas secundárias. A fila GX é publicada em memória compartilhada e iniciada por uma solicitação GSP. A relay queue contém eventos de interrupção e dados de framebuffer. Isso exige validar não só o parser da mensagem, mas também a propriedade dos handles, o backing físico, a publicação de memória, a ordenação e a conclusão.

Referências:
- [IPC — 3dbrew](https://www.3dbrew.org/wiki/IPC)
- [GSP Services — 3dbrew](https://www.3dbrew.org/wiki/GSP_Services)
- [GSP Shared Memory — 3dbrew](https://www.3dbrew.org/wiki/GSP_Shared_Memory)

### 6.4 PICA200

A documentação técnica independente descreve uma GPU com controladores de display, unidades de memory fill, motor de transferência e motor 3D. O GSP não é uma API gráfica de alto nível: é a interface de serviço para submissão de trabalho aos motores. As command lists representam escritas adiadas em registradores do motor 3D. O caminho de desenho envolve fetch de vértices ou vértices imediatos, processamento de shader e saída para renderização. A documentação também descreve endereçamento físico e formatos numéricos específicos.

Consequência para o Aceris: não basta validar o parser de command list ou renderizar um triângulo de fixture. Precisamos provar que os registradores, buffers, shaders e endereços usados pelo desenho vieram do estado preparado pelo guest e que os pixels chegam ao framebuffer selecionado pelo caminho GSP/LCD.

Referências:
- [PICA200 — Zitrus 3DS SDK (documentação técnica)](https://zitrus.gasinfinity.dev/docs/3ds/pica200/)
- [Nintendo OpenGL — 3dbrew](https://www.3dbrew.org/wiki/Nintendo_OpenGL)
- [GSP Shared Memory — 3dbrew](https://www.3dbrew.org/wiki/GSP_Shared_Memory)

A documentação comunitária contém áreas incompletas e comportamentos ainda não confirmados. Todo campo de opcode, formato de atributo, valor padrão ou detalhe de temporização que não esteja estabelecido por uma especificação confiável deve ser tratado como hipótese até existir um teste discriminante.

## 7. Estado observado do Aceris em 17/11/2026

Esta fotografia foi conferida no repositório `main` e no histórico de GitHub Actions nesta data. É um resumo de engenharia, não uma declaração de compatibilidade geral.

- **CI:** o commit `96906da3fdb91b623ed9296009d61e18bf486757` passou no workflow [44014209685](https://github.com/CarlosCosta07-s/Aceris/actions/runs/44014209685). A matriz executa verificações Rust em Linux, Windows e macOS e build Android `arm64-v8a`.
- **CPU:** existe cobertura extensa A32/Thumb, CP15/MMU/TLB, VFP e exceções; o roadmap ainda registra lacunas e testes de conformidade independentes.
- **3DSX:** parser, relocations, preparação e sessão ARM11 têm integração e testes sintéticos. Isso não prova compatibilidade de todo homebrew externo.
- **CIA/NCCH:** há parser e caminho de carga NoCrypto. `docs/REAL_HOMEBREW_TESTING.md` descreve um teste manual ignorado por padrão que exige um CIA local. A inspeção estrutural e a execução limitada de um frame não equivalem a gameplay nem a compatibilidade comercial.
- **GSP/LCD:** há um caminho guest→IPC/GSP→fila GX→PICA→DisplayTransfer→scanout em testes contínuos; o próprio roadmap registra campos PICA/GeometryPipeline ainda preparados por fixture host-side, além de limitações do shader mínimo e do framebuffer.
- **Frontends:** o desktop tem janela experimental X11 no Linux. Windows e macOS ainda não têm backend de janela. Android tem biblioteca nativa Rust e ABI; ainda não há Activity/APK instalável nem validação em aparelho físico.
- **GPU:** o roadmap marca pendências em decodificação tipada de instruções/operand descriptors de vertex shader, integração completa de fetch e draw, fragment pipeline, texturas, blending, stencil, profundidade persistente e validação independente de registradores.

A documentação de estado deve ser lida junto com [ROADMAP.md](ROADMAP.md), [REAL_HOMEBREW_TESTING.md](REAL_HOMEBREW_TESTING.md), [THREEDSX_ARM11_INTEGRATION.md](THREEDSX_ARM11_INTEGRATION.md) e [FRONTENDS.md](FRONTENDS.md).

## 8. Ordem inicial de trabalho orientada por evidências

1. **Executar o teste manual de homebrew já existente no ambiente que possui o arquivo fornecido legalmente.** Registrar PC, CPSR, instruções executadas, motivo de parada, SVCs/serviços observados, listas GSP e atualizações LCD. Não tratar a validação estrutural como boot aprovado.
2. **Formalizar a especificação do vertex shader PICA200.** Criar tabelas próprias de campos, formatos e operand descriptors a partir de documentação independente; separar o que está documentado do que é hipótese.
3. **Criar testes próprios do decoder.** Cobrir campos, valores-limite, codificações reservadas e rejeição explícita de formatos desconhecidos antes de habilitar novas famílias de instrução.
4. **Fechar DRAWARRAYS/DRAWELEMENTS e a origem guest dos dados.** Comprovar a proveniência guest de registradores, bases físicas, índices, vértices e estado do render target. Evitar fixture host-side para qualquer estado que o título real deveria escrever.
5. **Ligar o resultado ao LCD do guest.** Testar persistência/formato/stride do alvo, DisplayTransfer, sincronização e scanout das telas sem injetar metadados finais pelo host.
6. **Usar os logs do primeiro alvo para priorizar o kernel e os serviços faltantes.** Implementar serviço apenas quando um programa de referência demonstrar a necessidade e a documentação definir seu contrato.
7. **Validar PC e Android separadamente.** Build cruzado não substitui janela funcional, APK instalável, superfície real, entrada e ciclo de vida no dispositivo.

A primeira implementação de shader deve permanecer coordenada com o agente responsável pelo subsistema GPU. Este documento não autoriza editar arquivos atribuídos a outro agente.

## 9. Regra de conclusão

Uma funcionalidade só pode ser declarada concluída quando:
- seu contrato está documentado e a procedência das afirmações está registrada;
- os testes próprios cobrem sucesso, falha, limites e regressões relevantes;
- está conectada ao caminho real do guest, sem preparação host-side que esconda a funcionalidade ausente;
- as verificações pertinentes passaram e o workflow correspondente foi confirmado;
- limitações remanescentes estão explícitas;
- a execução em hardware ou dispositivo físico está identificada separadamente da validação sintética.

Nenhuma data estimada ou quantidade de testes substitui esses critérios.


## 10. PICA200 — viewport e mapeamento de profundidade (17/11/2026)

### Pergunta técnica

Quais registradores configuram o retângulo de viewport, a faixa de profundidade e os modos Z/W, e como converter a orientação PICA para superfícies Aceris com origem no canto superior esquerdo?

### Referências documentais independentes

- Mikage, *GPU Internal Registers*: https://docs.mikage.app/GPU/Internal_Registers/ — documentação pública, não oficial, consultada em 17/11/2026. Identifica largura/altura do viewport, inversos, origem signed 10-bit, depth scale/offset e os controles de profundidade. A página lista `0x04C` como sem nome e descreve `0x06D` como habilitação da faixa de profundidade. A licença da documentação não foi identificada nesta consulta.
- 3dbrew, *GPU Internal Registers*: https://www.3dbrew.org/wiki/GPU/Internal_Registers — wiki pública de engenharia reversa, não oficial; consultada em 17/11/2026. Usada como segunda fonte de documentação do mapa de registradores, não como especificação oficial.
- Azahar, repositório https://github.com/azahar-emu/azahar, revisão `11eceda5e0e682a1f44e396bf954a1b9137097ca`: `src/video_core/pica/regs_rasterizer.h` (blob `f0f25fb54e5d6808f480a2bf97bee030cd1241b9`), `src/video_core/pica/regs_internal.h` (blob `0af60a0e556d069f029c9905215cb1df6657061d`) e `src/video_core/renderer_software/sw_rasterizer.cpp` (blob `1e82f87667dda0c6ccc145cb318c789707b5ac23`). Os cabeçalhos dos arquivos declaram GPLv2 ou posterior; o `LICENSE.txt` no mesmo commit apresenta GNU GPLv3. A diferença é registrada como observada, sem conclusão jurídica. Consulta apenas conceitual; nenhum trecho, teste, shader ou estrutura foi copiado/adaptado. Data: 17/11/2026.

### Conclusão independente para o Aceris

- `0x041` e `0x043` armazenam metade da largura/altura do viewport em float24; o tamanho em pixels é duas vezes o valor.
- `0x042` e `0x044` armazenam os recíprocos associados à largura/altura. O Aceris os preserva em bruto para diagnóstico e uso futuro em derivadas/filtragem.
- `0x068` contém origem X/Y signed de 10 bits. A declaração de viewport consultada usa convenção PICA bottom-left/Y-up; o Aceris converte o limite inferior para a superfície top-left/Y-down usando a altura do alvo.
- `0x04D` é a escala de profundidade float24 (Near − Far) e `0x04E` o offset float24 (Near + polygon offset). A transformação usada no caminho de referência é `(z/w) × scale + offset`.
- `0x06D` é descrito pela documentação Mikage como controle de enable da faixa de profundidade. A revisão Azahar consultada representa o bit 0 como enum WBuffering=0/ZBuffering=1 e, no rasterizador software, aplica o fator W interpolado apenas no modo W. O Aceris segue essa interpretação para distinguir Z/W, mas a diferença de terminologia entre as fontes fica registrada como hipótese a confirmar em hardware legítimo.
- `0x04C` não foi implementado: a tabela Mikage o deixa sem nome e o layout Azahar consultado o reserva. Uma tentativa intermediária de tratá-lo como enable independente foi removida após essa verificação adicional.
- A profundidade Z é calculada como `(z/w) × scale + offset`. No modo W, o resultado recebe o W interpolado, equivalente a dividir pelo reciprocal-W interpolado no rasterizador Aceris.

### Limites e nível de confiança

A viewport é sustentada por documentação técnica pública não oficial e pelo layout de registradores estudado. A escala/offset está descrita em documentação; a interpretação Z/W de `0x06D` tem divergência de terminologia e permanece pendente de hardware. Os testes Aceris verificam o contrato implementado, não equivalência física. Ainda faltam comparação em hardware legítimo, precisão/quantização exata, scissor, culling, polygon offset aplicado como estado real, depth/stencil e persistência do depth buffer em memória.

A implementação Aceris foi escrita separadamente em Rust. Não foi copiado, traduzido, portado ou adaptado código-fonte, testes, assets ou shaders dos projetos consultados.


## 11. PICA200 — instruções aritméticas EX2 e LG2 (17/11/2026)

### Pergunta técnica

Quais são os números de opcode e o formato de operandos de EX2/LG2, qual componente é usado como entrada escalar e como o resultado é distribuído pelos lanes de destino?

### Referências consultadas

- 3dbrew, *GPU/Shader Instruction Set*: https://www.3dbrew.org/wiki/GPU/Shader_Instruction_Set — documentação comunitária de engenharia reversa, consultada em 17/11/2026. Descreve EX2 como exponencial base 2 do primeiro componente do SRC1, com resultado replicado nos quatro lanes; LG2 como logaritmo base 2 do primeiro componente, também replicado. A licença da página não foi identificada nesta consulta.
- Azahar, repositório https://github.com/azahar-emu/azahar, revisão `11eceda5e0e682a1f44e396bf954a1b9137097ca`: `src/video_core/shader/shader_jit_x64_compiler.cpp`. A tabela de instruções associa o opcode `0x05` a EX2 e `0x06` a LG2, ambos pelo caminho de instrução unária. O cabeçalho do arquivo declara GPLv2 ou posterior; o `LICENSE.txt` na raiz da mesma revisão contém GPLv3. A diferença entre cabeçalho e licença de raiz é registrada como observada, sem conclusão jurídica. A fonte foi consultada somente para confirmar a tabela de opcodes/formato; nenhum código, teste, fixture, shader ou estrutura foi copiado, traduzido, portado ou adaptado. Data: 17/11/2026.

### Conclusão e implementação independente

- O Aceris reconhece EX2 no opcode `0x05` e LG2 no opcode `0x06`, ambos como formato unário.
- A execução usa o primeiro lane do SRC1 depois do swizzle/negação do operand descriptor e replica o resultado nos quatro componentes de destino; a máscara de destino existente continua controlando quais componentes são escritos.
- A implementação própria em Rust usa `f32::exp2` e `f32::log2`. Isso não declara precisão float24 nem equivalência com as aproximações internas do hardware PICA200.
- Foram adicionados testes de valores positivos e negativos para EX2, logaritmo de potência de dois, swizzle de componente, máscara parcial e os resultados IEEE de `log2(0)` e `log2(negativo)`.
- DST permanece explicitamente não implementada: 3dbrew a lista como opcode `0x04`, mas a tabela JIT consultada em Azahar o deixa como desconhecido. A divergência exige investigação independente antes de habilitar a instrução. LITP também permanece fora do subconjunto porque seus efeitos sobre condition codes não estão implementados.



## 12. PICA200 — DisplayTransfer, layouts tiled e recorte (18/11/2026)

### Pergunta técnica

Quais flags selecionam o layout da entrada/saída do GX DisplayTransfer, quando o bit de crop deve ser informado e quais restrições de dimensão e blocos precisam ser preservadas?

### Referências consultadas

- Mikage, *GPU / External Registers*: https://docs.mikage.app/GPU/External_Registers/ — documentação comunitária de engenharia reversa, não oficial, consultada em 18/11/2026. Descreve os bits 0, 1, 2, 3, 5, 8–10, 12–14, 16 e 24–25 do registrador de flags do Transfer Engine; o bit 1 seleciona entrada linear/saída tiled, o bit 5 seleciona tiled→tiled e é incompatível com bit 1, e o bit 2 é necessário quando a largura de saída é menor que a largura de entrada. A mesma página registra o mínimo 64×16 para tiled→linear, alinhamento de largura dependente do formato, blocos 32×32 e downscale com box filter 2×1/2×2. Licença da documentação não identificada.
- 3dbrew, *GPU / External Registers*: https://www.3dbrew.org/wiki/GPU/External_Registers — wiki pública de engenharia reversa, não oficial, consultada em 18/11/2026. Registra o mesmo mapa de flags e restrições. Como os dados são semelhantes aos da documentação Mikage, esta consulta é corroborativa, mas não é tratada como prova independente de hardware.
- devkitPro/libctru, `libctru/include/3ds/gpu/gx.h`, commit `6ef91576ae20d6bc9f9af261ec5989ffc0c1e0f4` (blob `da32c98bfad0ebdb6267ab33e1eae1fe3a0fe556`): https://github.com/devkitPro/libctru/blob/6ef91576ae20d6bc9f9af261ec5989ffc0c1e0f4/libctru/include/3ds/gpu/gx.h — consultado apenas para compreender os nomes públicos das flags e os modos de escala GX. O README da mesma revisão contém uma licença permissiva no estilo zlib. Não foi usado como especificação de comportamento físico e nenhum código, função, estrutura ou teste foi incorporado.
 
### Contrato adotado no Aceris

- Com bit 1 limpo, a entrada é tiled 8×8 Morton; a saída é linear por padrão.
- Com bit 1 ativo, a entrada é linear e a saída é tiled 8×8 Morton.
- Com bit 5 ativo, a entrada e a saída são tiled 8×8 Morton. A combinação simultânea com bit 1 é rejeitada.
- Quando a largura de saída é menor que a largura de entrada, bit 2 deve estar ativo. A rotina usa dimensões de entrada para endereçar a origem e dimensões de saída para endereçar a superfície de destino, sem assumir pitches idênticos.
- A implementação mantém a política de staging: valida e lê a origem, prepara a saída completa e somente então escreve o destino. Isso preserva o destino em erros de validação/leitura e permite origem/destino sobrepostos.
- Os testes próprios cobrem conversão linear↔tiled, tiled→tiled, flip, crop retangular e ausência de escrita quando falta a flag de crop ou a faixa de origem é inválida.

### Limites e nível de confiança

O trabalho publicado cobre somente blocos 8×8 e execução síncrona no backend software. O modo 32×32, o downscale por box filter, as restrições de alinhamento por formato, a matriz de conversões que produz PPF, os efeitos em combinações atípicas de dimensões e a temporização real precisam de fixtures adicionais e, quando possível, observação em hardware legítimo. A implementação não declara precisão ou compatibilidade física integral.

A alteração do Aceris foi escrita independentemente em Rust. Nenhum código, teste, shader, asset ou dependência de terceiros foi copiado ou adaptado.

## 13. PICA200 — DisplayTransfer e matriz de conclusão PPF (18/11/2026)

### Pergunta técnica

A conclusão do GX DisplayTransfer sempre sinaliza PPF? Quais combinações de formato de origem/destino documentadas produzem a interrupção no modo tiled→linear e tiled→tiled?

### Referências consultadas

- 3dbrew, *GPU/External Registers*: https://www.3dbrew.org/wiki/GPU/External_Registers — tabela de conversões do Transfer Engine para tiled→linear; a seção tiled→tiled declara que usa a mesma tabela. A wiki separa as combinações que geram interrupção e resultado correto das que não geram interrupção. Consulta em 18/11/2026. Fonte comunitária de engenharia reversa, não oficial.
- Mikage, *GPU/External Registers*: https://docs.mikage.app/GPU/External_Registers/ — confirma os bits de modo e as diferenças entre tiled→linear, linear→tiled e tiled→tiled, mas a página consultada não apresenta a mesma tabela detalhada de PPF. Consulta em 18/11/2026. Fonte comunitária não oficial.

### Matriz adotada (tiled→linear e tiled→tiled)

Ordem das colunas: RGBA8, RGB8, RGB565, RGB5A1, RGBA4. `PPF` indica que a fonte documenta interrupção após a transferência.

| Origem \ Destino | RGBA8 | RGB8 | RGB565 | RGB5A1 | RGBA4 |
|---|---:|---:|---:|---:|---:|
| RGBA8 | PPF | PPF | PPF | PPF | PPF |
| RGB8 | — | PPF | — | — | — |
| RGB565 | — | — | PPF | PPF | PPF |
| RGB5A1 | — | — | PPF | PPF | PPF |
| RGBA4 | — | — | PPF | PPF | PPF |

### Implementação Aceris

- `display_transfer_signals_ppf(flags, source_format, destination_format)` codifica a tabela como função pura e pública. Para o modo bit 1 (linear→tiled), preserva temporariamente o comportamento anterior de sinalizar PPF para todos os pares, pois a tabela consultada é descrita explicitamente para tiled→linear e tiled→tiled, não para linear→tiled.
- `System::dispatch_gsp_display_transfer` devolve se o par exige PPF; o dispatcher GX contabiliza a transferência concluída e atualiza a metadata LCD separadamente, e só enfileira PPF quando o helper informa que a combinação dispara a interrupção.
- Teste de tabela-verdade cobre os 25 pares para o modo tiled e um teste separado protege o comportamento atual de linear→tiled.
- O resultado da transferência em memória continua síncrono. A condição PPF não prova latência, ordenação de barramento ou temporização real do hardware.

### Limites

A matriz é documentação não oficial e ainda não foi comparada com hardware físico. Linear→tiled permanece com regra conservadora e precisa de fonte/testes específicos. A integração `gsp_gx_display_transfer_executes_tiled_to_linear_and_reports_completion` agora verifica duas execuções na fila real: RGBA8→RGBA8 enfileira PPF; RGB8→RGBA8 converte os bytes de destino, incrementa a conclusão, mas não acrescenta um segundo PPF. As combinações 32×32/downscale e a temporização real permanecem pendentes.

## 14. PICA200 — tiled→tiled com downscale 2×2 (18/11/2026)

### Pergunta técnica

Como o modo GX tiled→tiled deve gerar níveis menores de textura ou superfícies antialiasing, e quais dimensões/alinhamentos precisam ser validados antes de aceitar a transferência?

### Referências consultadas

- 3dbrew, *GPU/External Registers*: https://www.3dbrew.org/wiki/GPU/External_Registers — descreve tiled→tiled como modo utilizado com downscale 2×2, registra as restrições de saída não maior que a entrada, largura mínima 64, altura mínima 32 e alinhamento em bytes por formato. A mesma seção afirma que a matriz de conversões e a conclusão PPF seguem tiled→linear. Fonte comunitária de engenharia reversa, não oficial, consulta em 18/11/2026.
- Mikage, *GPU/External Registers*: https://docs.mikage.app/GPU/External_Registers/ — documenta bit 5 como tiled→tiled, incompatibilidade com bit 1, bit 16 para blocos 32×32 e bits 24–25 como downscale box-filter 2×1/2×2. Consulta em 18/11/2026. Fonte comunitária não oficial.
- devkitPro/libctru, `libctru/include/3ds/gpu/gx.h`, commit `6ef91576ae20d6bc9f9af261ec5989ffc0c1e0f4`: https://github.com/devkitPro/libctru/blob/6ef91576ae20d6bc9f9af261ec5989ffc0c1e0f4/libctru/include/3ds/gpu/gx.h — enum pública `GX_TRANSFER_SCALE_XY` para 2×2 AA e `GX_TRANSFER_SCALE_X` para 2×1. Usada apenas para nomenclatura API; sem código incorporado.
- Citro3D, `source/texture.c`, versão consultada em 18/11/2026: https://github.com/devkitPro/citro3d/blob/master/source/texture.c — consulta contextual sobre geração de mipmaps e a existência de um caminho CPU separado; não usada como especificação do Transfer Engine. Nenhum código, shader, teste ou estrutura foi copiado, traduzido ou adaptado.

### Contrato implementado

- O modo bit 5 usa entrada e saída em tiles Morton 8×8; a combinação com bit 1 continua recusada.
- O campo de escala deve ser 2 (2×2). O Aceris adota dimensões explícitas: largura e altura da entrada iguais ao dobro das dimensões da saída.
- A saída deve ter largura mínima 64 e altura mínima 32. O alinhamento da linha de saída é de 64 bytes para RGB8/RGBA8 e 128 bytes para RGB565/RGB5A1/RGBA4.
- Cada pixel de saída consome o bloco correspondente de 2×2 pixels de entrada. Os quatro valores RGBA são acumulados em inteiros de 16 bits e divididos por quatro; a saída passa pelo codec do formato de destino.
- A flag crop bit 2 é exigida pelo contrato comum quando a largura da saída é menor que a largura de entrada.
- A origem inteira é staged antes da escrita do destino. Os testes usam cores constantes por bloco 2×2 para verificar o mapeamento sem depender do arredondamento de amostras fracionárias.
- A tabela PPF para tiled→tiled continua a mesma matriz documentada para tiled→linear.

### Limites e hipóteses

A documentação pública não especifica o arredondamento interno do box filter, a precisão intermediária, a ordem de quantização, nem a temporização. O Aceris usa divisão inteira truncada por quatro como modelo determinístico; isso não é declaração de equivalência física. A interpretação de dimensões como entrada = 2× saída é o contrato adotado para uma redução 2×2 explícita, testado sinteticamente, mas ainda não confirmado em hardware legítimo. Downscale 2×1, escala no caminho tiled→linear, blocos 32×32 e combinações 32×32 + scale continuam sem suporte.

A implementação foi escrita independentemente em Rust e não incorpora código, assets, shaders, fixtures ou dependências de terceiros.

## 15. PICA200 — blocos 32×32 no render target e DisplayTransfer (18/11/2026)

### Pergunta técnica

Como o registrador de framebuffer seleciona o modo de blocos 32×32 e qual contrato a transferência exige para ler um framebuffer nesse modo?

### Referências documentais independentes

- 3dbrew, *GPU/Internal Registers*: https://www.3dbrew.org/wiki/GPU/Internal_Registers — descreve `GPUREG_FRAMEBUFFER_BLOCK32` (`0x11B`), bit 0: 0 = blocos 8×8; 1 = blocos 32×32. A própria documentação indica que, para untile do color buffer nesse modo, deve-se usar o bit 16 das flags de DisplayTransfer; também registra que as vantagens do modo não são conhecidas. Fonte comunitária de engenharia reversa, não oficial, consulta em 18/11/2026.
- 3dbrew, *GPU/External Registers*: https://www.3dbrew.org/wiki/GPU/External_Registers — bit 16 seleciona blocos 32×32 em vez dos 8×8 habituais e as dimensões efetivas de saída devem ser múltiplas de 32, mesmo com crop bit 2. Fonte comunitária de engenharia reversa, não oficial, consulta em 18/11/2026.
- Mikage, *Internal Registers*: https://docs.mikage.app/GPU/Internal_Registers/ — confirma a seleção 8×8/32×32 e a necessidade do bit 16 do DisplayTransfer para untile. A documentação não descreve a ordem interna dos pixels do bloco 32×32. Fonte comunitária não oficial, consulta em 18/11/2026.
- Mikage, *External Registers*: https://docs.mikage.app/GPU/External_Registers/ — confirma o bit 16 e o requisito de dimensões de saída múltiplas de 32, inclusive com crop. Fonte comunitária não oficial, consulta em 18/11/2026.

### Modelo implementado no Aceris

- `PicaRenderTargetConfig` escolhe tile edge 8 ou 32 a partir de `GPUREG_FRAMEBUFFER_BLOCK32`.
- O armazenamento usa uma grade row-major de blocos quadrados; dentro de cada bloco, os bits X/Y são intercalados em ordem Morton/Z. Para 8×8, são 3 bits por eixo; para 32×32, são 5 bits por eixo.
- `DisplayTransferLayout` agora distingue `Tiled8x8Morton` e `Tiled32x32Morton`. O bit 16 seleciona a mesma organização para o lado tiled da transferência: entrada em tiled→linear, saída em linear→tiled e ambos os lados em tiled→tiled.
- `display_transfer_buffer_sizes` calcula os spans padded pelo tamanho do tile escolhido; `execute_display_transfer` usa a mesma função de offset para leitura e gravação, preservando o staging e a validação de intervalos.
- A validação exige que as dimensões físicas efetivas de saída sejam múltiplas de 32 no modo bit 16.
- Testes próprios cobrem bijeção Morton 32×32, round-trip rasterizer→memória física→RGBA8, round-trip linear→tiled→linear e rejeição de dimensões de saída que não são múltiplas de 32.
- A integração `gsp_gx_display_transfer_executes_tiled_to_linear_and_reports_completion` adiciona uma terceira chamada pela fila GX, com bit 16, e verifica pixels no framebuffer linear e a terceira notificação PPF.

### Limites e confiança

A documentação identifica a seleção do bloco e a flag de transferência, mas não especifica explicitamente a ordem interna dos pixels dentro de um bloco 32×32. O Aceris generaliza a organização Morton usada em 8×8 para cinco bits por eixo, mantendo tiles em ordem row-major. Isso é uma hipótese explícita e testável, não uma afirmação de equivalência física. Não houve comparação com framebuffer capturado de hardware legítimo. Também permanecem pendentes o sentido exato do bit de flip do render target, o arredondamento físico do box filter e a temporização assíncrona.
## 16. GSP/GX TextureCopy — pitches independentes de origem e destino (18/11/2026)

### Pergunta técnica

Como o GX TextureCopy interpreta largura de linha, gap e tamanho total quando a superfície de origem e a de destino possuem pitches diferentes?

### Referências consultadas

- 3dbrew, *GPU/External Registers — TextureCopy*: https://www.3dbrew.org/wiki/GPU/External_Registers — descreve TextureCopy como cópia raw sem conversão de formato. Os parâmetros de entrada e saída definem largura de linha e gap; o registrador de tamanho define o total de bytes efetivamente copiados, sem contar os gaps. A documentação também informa que a engine lê e escreve linhas até consumir esse total. Fonte comunitária de engenharia reversa, não oficial, consulta em 18/11/2026.
- Mikage, *GPU/External Registers — TextureCopy*: https://docs.mikage.app/GPU/External_Registers/ — documenta larguras/gaps de entrada e saída separadas, cada campo em unidades de 16 bytes, e exemplifica recorte de retângulos entre surfaces com pitches diferentes. Afirma que gaps não entram no tamanho total copiado. Fonte comunitária não oficial, consulta em 18/11/2026.
- 3dbrew, *GSP Shared Memory — TextureCopy*: https://www.3dbrew.org/wiki/GSP_Shared_Memory — descreve os campos da entrada GX: source, destination, total size, parâmetros independentes e flags. Fonte comunitária de engenharia reversa, não oficial, consulta em 18/11/2026.
- Mikage, *GSPGPU:SetTextureCopy*: https://docs.mikage.app/GSPGPUSetTextureCopy/ — confirma o contrato IPC: endereço de origem/destino, tamanho, parâmetros separados e bit 2/bit 3. Fonte comunitária não oficial, consulta em 18/11/2026.

### Interpretação implementada no Aceris

- Em gap mode (bit 2), cada parâmetro de lado é decodificado como `line_width = low16 * 16` e `gap = high16 * 16`. Bit 3 habilita TextureCopy raw.
- O tamanho é interpretado como um fluxo lógico contínuo de bytes copiados. A origem é consumida em blocos de até `source_line_width`; após cada bloco, o cursor avança por `source_line_width + source_gap`. O destino recebe o mesmo fluxo, mas segmentado em blocos de até `destination_line_width`, avançando por `destination_line_width + destination_gap`.
- Assim, o número de linhas de leitura é `ceil(size/source_line_width)` e o número de linhas de escrita é `ceil(size/destination_line_width)`. A última linha de cada lado pode ser parcial; gaps nunca contam para o tamanho total.
- Antes de ler ou escrever, o backend valida separadamente cada span de origem e cada span de destino. Depois faz staging de todo o fluxo de origem e só então grava o destino, mantendo comportamento determinístico em caso de sobreposição.
- `TextureCopyReport` agora informa `source_rows_transferred` e `destination_rows_transferred`, além de bytes transferidos e uso de gaps.

### Cobertura de testes

- `gap_mode_copies_rows_and_skips_independent_source_and_destination_gaps`: mesmo pitch com gaps distintos.
- `gap_mode_copies_different_source_and_destination_line_widths`: origem 32 bytes + gap16, destino16 + gap16; 192 bytes resultam em 6 linhas lidas e 12 gravadas.
- `gap_mode_copies_different_line_widths_with_partial_final_rows`: origem16 + gap16, destino32 + gap16; 200 bytes resultam em 13 linhas lidas e 7 gravadas, com última linha parcial em ambos os lados.
- `gsp_gx_texture_copy_copies_gapped_rows_and_signals_ppf`: envia a configuração assimétrica pela GX queue e verifica os bytes e gaps de destino, além do evento PPF.
- Os testes anteriores de transferência contígua, preservação do destino em faixa inválida, aliases VRAM e regiões sobrepostas continuam no módulo.

### Limites e confiança

A interpretação é sustentada pelas descrições públicas de parâmetros separados e de cópia até o total de bytes, mas ainda não foi comparada a um console físico. A execução do Aceris continua síncrona; a temporização do Transfer Engine, `fail-if-busy`, arbitragem GSP e comportamento em parâmetros que travam o hardware permanecem fora deste modelo. O limite defensivo de 64 MiB é política do emulador, não afirmação sobre o hardware.

## 17. Estado do projeto — 22/11/2026

> **Estado verificado em 22/11/2026 — HEAD 0dc68f9a2f0b17253cc491a1d3dd363fdffa1a3c.** CI aprovada em Linux, Windows, macOS e Android arm64-v8a. O homebrew Lua Player Plus Cookie Clicker em CIA NoCrypto carregou, executou código ARM11, leu RomFS e desenhou sua própria tela de erro. csndInit passou após HLE inicial de csnd:SND, mas Sound.init ainda falha. Nenhum jogo jogável foi validado.

A última CI verificada é o workflow 2244 (run 44968347424): jobs Linux, Windows, macOS e Android ARM64 concluídos com sucesso. A validação real ainda é limitada ao homebrew Cookie Clicker, que chega à própria tela de erro por falha na inicialização do módulo Sound. Nenhuma conclusão transforma serviços HLE ou GPU em compatibilidade comprovada de jogos.

## PICA200 procedural texture unit — register evidence (22/11/2026)

- The public register map documents `GPUREG_TEXUNIT_CONFIG` bit 10 as the procedural unit enable and bits 8–9 as its coordinate-set selector. `PROCTEX0..5` configure wrapping, RGB/alpha mapping, noise parameters, LOD/width and mip offsets; `PROCTEX_LUT` selects one of five LUT types and a starting index, and `PROCTEX_LUT_DATA0..7` are FIFO aliases.
- The tables documented by the register map are 128-entry noise/RGB-map/alpha-map tables and 256-entry color/color-difference tables. The implementation in this step models only their guest-side FIFO storage and index advancement; it does not claim correct texel generation or sampling.
- Public references: [PICA200 internal register map](https://docs.mikage.app/GPU/Internal_Registers/) and [procedural texture pipeline overview](https://docs.mikage.app/GPU/Procedural_Texture_Generation/). The latter explicitly notes that little is known about the noise module; the observed four-stage model is Noise → Repeat → Base Shape G(u,v) → F(g)/color lookup. No other emulator source code was used.

### Typed decode follow-up (22/11/2026)

- Decoded register fields mirror the published PROCTEX0..5 table: clamp modes, RGB/alpha mapping selectors, separate-alpha/noise flags, coordinate shifts, raw noise amplitude/phase/frequency, minification/mipmap filter, min/max LOD, width and mip offsets. Float/fixed encodings are retained raw.
- LUT helpers decode the documented fixed0.0.12 value plus signed 12-bit difference, RGBA8 color entries and signed 8-bit per-channel color differences. These helpers are data decoding only, not proof of the full sampler algorithm.
- Evidence: [PICA internal register documentation](https://docs.mikage.app/GPU/Internal_Registers/), register descriptions and LUT formats. The function sequence and remaining uncertainty are separately described in [procedural texture generation overview](https://docs.mikage.app/GPU/Procedural_Texture_Generation/) and the DMP CEDEC 2012 report.

### Procedural LUT interpolation evidence (22/11/2026)

- The public register map identifies a 12-bit unsigned value and a 12-bit two's-complement difference for noise/RGB/alpha LUT entries. The independent Citra/Azahar software references describe that signed difference as approximately [-0.5, 0.5) and normalize both fields by 4095; Aceris now uses the same normalization rather than interpreting the difference as [-1, 1).
- The implementation interpolates a selected curve entry as `value/4095 + signed_delta/4095 * fraction`, and a color channel as `current + 2*signed_half_delta*fraction`. It returns floating-point channels without applying unverified rounding/saturation.
- Cross-check (paraphrased; no source code copied): Azahar `src/video_core/pica/pica_core.h` and `src/video_core/renderer_software/sw_proctex.cpp` at commit `fd4c9abd98345dbefff9cef07aadaf61ee1f683d`; Citra `src/video_core/pica_state.h` and `src/video_core/swrasterizer/proctex.cpp` at commit `302b0c3bc4312bc96489c11584a97664894b343f`. Both define the signed delta's half-range and divide it by 4095. This is a software-reference cross-check, not a claim of physical-hardware verification.
- These formulas cover interpolation after an entry/index has already been selected. They do not assert hardware rounding, the complete coordinate-to-segment mapping, or the noise generator.

### G(u,v) equation helper (22/11/2026)

- Public register docs enumerate U, U², V, V², (U+V)/2, (U²+V²)/2, sqrt(U²+V²), min(U,V), max(U,V) and Rmax mapping selectors. The CEDEC 2012 DMP presentation summary says G produces basic shapes such as horizontal/vertical lines, circles and squares.
- The code implements the nine explicit equations as a pure raw helper, with no coordinate-domain assumptions, noise/wrapping, F(g), or clamping. Rmax remains unsupported because a reliable equation is not published in the consulted sources.
- Evidence: [PICA200 register map](https://docs.mikage.app/GPU/Internal_Registers/) and [4Gamer's CEDEC 2012 report, based on DMP's session](https://www.4gamer.net/games/017/G001762/20120822007/).

### F(g) helper and confidence boundary (22/11/2026)

- The procedural-texture overview documents two known F options: identity and triangle. The CEDEC 2012 report explains that a triangle-like F makes colors traverse the lookup table and repeat in reverse, but neither source publishes its exact equation.
- The isolated `Triangle` helper uses the conventional tent wave `1 - abs(2*g - 1)` for g in [0,1]. This is an explicit mathematical interpretation, not a claim about verified PICA200 output. It is not connected to texture sampling until a hardware/reference comparison can confirm it.
- Evidence: [3dbrew procedural texture pipeline](https://docs.mikage.app/GPU/Procedural_Texture_Generation/) and [4Gamer's CEDEC 2012 report](https://www.4gamer.net/games/017/G001762/20120822007/).


### Validação numérica do helper G(u,v) (22/11/2026)

- O contrato de evaluate_raw aceita coordenadas finitas e devolve a avaliação matemática não normalizada. Mesmo sem entradas NaN/inf, operações como U², (U+V)/2, (U²+V²)/2 e sqrt(U²+V²) podem transbordar para valores não finitos em f32.
- O helper foi endurecido para retornar None quando o resultado calculado não é finito. Testes de regressão cobrem os quatro caminhos de overflow e preservam um resultado finito fora de [0,1] para confirmar que não foi introduzido clamp implícito.
- As fontes consultadas continuam limitadas às equações G publicadas. A documentação de registradores lista Rmax e cinco modos de clamp, mas não define as equações para Rmax/Pulse nem as regras completas de wrapping; esses modos não foram implementados por aproximação.

### Procedural texture coordinate routing (22/11/2026)

- The public GPUREG_TEXUNIT_CONFIG register table defines bits 8–9 as the coordinate source for texture unit 3: selector 0 routes Texture 0 coordinates, selector 1 routes Texture 1 coordinates, and selector 2 routes Texture 2 coordinates. Selector 3 is not listed as valid.
- Aceris now decodes this selector into PicaProceduralTextureCoordinateSource and preserves selector 3 as Reserved(3). Tests cover all four encodings. No coordinate transformation or fragment sampling is implied by the snapshot.
- Evidence: [3dbrew PICA200 internal register map](https://3dbrew.org/wiki/GPU/Internal_Registers) and [Mikage PICA200 internal register map](https://docs.mikage.app/GPU/Internal_Registers/).

### Procedural coordinate-pair routing helper (22/11/2026)

- `PicaProceduralTextureConfig::select_coordinates` resolves the decoded Texture0/1/2 source into one raw `[u, v]` pair from the three interpolated texture-coordinate pairs.
- The helper returns that pair unchanged. Out-of-range finite values are not clamped or normalized, and a reserved selector returns `None`. Synthetic tests use distinct pairs and non-unit values to protect this raw routing contract.
- This does not implement coordinate shifts, noise, wrapping, G/F evaluation, procedural LUT sampling, mip selection/filtering, or fragment-pipeline integration.

### PROCTEX0 mapping-selector coverage and source discrepancy (22/11/2026)

- A regression test now covers selector values 0–15 independently in the RGB and alpha nibbles, including the reserved encodings, and toggles the separate-alpha bit independently.
- The register map explicitly lists selectors 0–9: nine equations plus Rmax. The procedural-pipeline overview separately describes G as having “one of six functions”. These descriptions are not reconciled by the public material consulted here; the implementation follows the explicit register table and leaves Rmax unsupported.
- The test validates register decoding only. It does not establish how separate-alpha affects later consumption, choose LUT indices, generate noise, or validate texels on hardware.
- Evidence: [PICA200 internal register map](https://docs.mikage.app/GPU/Internal_Registers/) and [procedural texture generation overview](https://docs.mikage.app/GPU/Procedural_Texture_Generation/).
## Atualização PROCTEX: Rmax, ruído de referência e otimizações (25/11/2026)

### Rmax e saturação

- O código aberto do Azahar em `src/video_core/renderer_software/sw_proctex.cpp` define `RMax` como `((u + v) * 0.5 + sqrt(u*u + v*v)) * 0.5`, com saturação em 1.0; a distância radial também satura em 1.0 antes da LUT. O Aceris reimplementa as fórmulas em Rust original e separa `evaluate_raw` de `evaluate_for_lookup`.
- O caminho de software consultado usa o combinador G selecionado para chamar diretamente a LUT de mapeamento. Não há uma etapa F(g) independente demonstrada por esse código. O helper triangular que existe no Aceris permanece isolado, sem conexão com o sampler, até que a seleção/semântica real seja confirmada.

### Ruído procedural — modelo de referência de software

- A implementação consultada em Azahar (`fd4c9abd98345dbefff9cef07aadaf61ee1f683d`, `src/video_core/renderer_software/sw_proctex.cpp`) decodifica fase e frequência como binary16; usa amplitude fixa assinada dividida por 4095; gera hashes 1D/2D para os quatro cantos da célula; usa a LUT de ruído para os pesos dos eixos; e combina os quatro gradientes por interpolação bilinear.
- A própria fonte comenta que os resultados do ruído foram verificados contra hardware, mas que não se sabe se o algoritmo é o mesmo utilizado internamente pelo hardware. Portanto, o Aceris chama isso de modelo de compatibilidade de software, não de reprodução física bit a bit. Nenhum código C++ foi copiado: o cálculo foi reescrito em Rust.
- A ordem descrita pela referência é importante: calcula os offsets de shift antes de gerar ruído, soma ruído com amplitudes U/V separadas, aplica `abs`, soma shifts e só então executa o clamp. O sampler do Aceris mantém essa ordem.
- O Aceris pré-decodifica frequência/fase binary16 e amplitudes uma vez por estado de desenho; captura a LUT de ruído apenas quando habilitada. Para cada fragmento, calcula os hashes de `x`, `x+1`, `y`, `y+1` uma vez e compartilha os quatro resultados pelos quatro gradientes. Isso reduz hashes redundantes sem alterar a fórmula. Não foi publicada uma medição quantitativa do ganho; os benchmarks CI apenas constroem os exemplos release.
- Testes no Aceris: decodificação binary16 e amplitude assinada; coeficiente determinístico; influência do ruído no texel via sampler; rejeição de fase/frequência não finitas na captura; igualdade do gradiente com os hashes pré-computados em 576 pontos de grade.

### Limites e validação multiplataforma

- **Estado histórico registrado em 24/11/2026, parcialmente superado em 04/12/2026 (ver seção 8.6):** mipmap e bias não nulo ainda não eram suportados naquele snapshot. Seletores reservados e parâmetros não finitos retornavam erro. F(g) triangular continua sem conexão ao sampler; a unidade 3 estar integrada à entrada Texture3 do TEV, por si só, não equivale a suporte completo a PROCTEX.
- Os workflows `45530579072` e `45531640771` passaram em Linux, Windows, macOS e Android ARM64, incluindo formatação, build, Clippy, testes e benchmarks. Esses resultados validam a compilação/testes sintéticos, não a equivalência com console real nem a compatibilidade de um jogo específico.
- Próxima validação necessária: coletar uma captura de um jogo/homebrew que use PROCTEX, comparar o comportamento do sampler no contexto do draw real e medir o impacto com benchmark de rasterização representativo.


## Azahar PICA200 — tabelas de seleção e wrapping (26/11/2026)

### Auditoria de licença e revisão consultada

- Repositório consultado: [azahar-emu/azahar](https://github.com/azahar-emu/azahar), branch `master`, commit `c621eafbf316699c55f4c9c0c689d4e49498d360` (25/11/2026). A licença geral do repositório nesse commit é GPL-3.0.
- Arquivos PICA consultados e cabeçalhos individuais:
  - `src/video_core/pica/regs_texturing.h` — GPLv2-or-later.
  - `src/video_core/renderer_software/sw_texturing.cpp` — GPLv2-or-later.
  - `src/video_core/renderer_software/sw_rasterizer.cpp` — GPLv2-or-later.
  - `src/video_core/pica/regs_lighting.h` — GPLv2-or-later.
- Os arquivos foram lidos para identificar seletores, valores reservados e efeitos observáveis dos registradores. Nenhuma implementação, tabela de código, teste, shader, fixture ou asset foi copiado, traduzido, portado ou reproduzido estruturalmente. Os tipos Rust, as funções de consulta, o tratamento de erros e os testes de Aceris foram escritos de forma independente.
- A página pública 3dbrew para registradores internos documenta os modos de wrap 0–3; os modos 4–7 são tratados aqui como evidência de referência de software (E2), não como confirmação física de hardware. Não inferir suporte de hardware apenas porque Azahar os implementa.

### Seletores de tipo de textura

| Valor | Tipo | Estado no Aceris |
|---:|---|---|
| 0 | 2D | Aceito |
| 1 | Cube | Explicitamente não suportado |
| 2 | Shadow 2D | Explicitamente não suportado |
| 3 | Projection 2D | Aceito pelo decoder atual |
| 4 | Shadow Cube | Explicitamente não suportado |
| 5 | Disabled | Rejeitado se a unidade estiver marcada como habilitada |
| 6–7 | Reservado | Preservado como seletor reservado |

O tipo é interpretado apenas para a unidade 0; as unidades 1 e 2 não reutilizam esse campo.

### Seletores de wrapping S/T

| Valor | Modo | Comportamento modelado |
|---:|---|---|
| 0 | ClampToEdge | Limita coordenadas ao intervalo e aos texels da borda |
| 1 | ClampToBorder | Coordenadas negativas ou além da dimensão usam a cor de borda |
| 2 | Repeat | Repetição periódica |
| 3 | MirroredRepeat | Repetição com espelhamento |
| 4 | ClampToEdge2 | Coordenada negativa repete; coordenada não negativa limita à borda |
| 5 | ClampToBorder2 | Coordenada negativa repete; coordenada positiva fora da textura usa a cor de borda |
| 6 | Repeat2 | Alias de repetição |
| 7 | Repeat3 | Alias de repetição |

Amostragem bilinear preserva os taps externos nos modos de borda para que contribuam com a border color. O valor exatamente igual a 1.0 é tratado como borda nos modos 1/5 e como último texel nos modos clamp-to-edge.

### Configurações de iluminação

O campo de configuração aceita os códigos 0–6 e 8; o código 7 não é usado. A tabela abaixo descreve quais samplers podem participar de cada configuração, sem afirmar que as fórmulas de iluminação estejam integralmente validadas em hardware.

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

O banco contém 24 LUTs: D0 (0), D1 (1), FR (3), RB (4), RG (5), RR (6), oito tabelas de spotlight (8–15) e oito de distance attenuation (16–23). Os seletores 2 e 7 não são atribuídos a esses samplers. O Aceris já armazena as 24 tabelas; esta etapa torna os códigos de configuração e a matriz de disponibilidade explícitos e testáveis.

### Implementação e limites

- Aceris: `crates/aceris-core/src/gpu/texture.rs` e `crates/aceris-core/src/gpu/lighting.rs`.
- Testes novos verificam seletores de tipo e wrapping, modos assimétricos, aliases 6/7, borda superior e matriz de configuração de iluminação.
- Cube maps, shadow maps completos, geometry shader, gas, clipping e depth offset continuam com limites explícitos. Reconhecer um seletor não significa simular a funcionalidade inteira.
- Confiança: os modos 0–3 também aparecem na documentação independente consultada; 4–7 têm correspondência com a referência de software, mas ainda precisam de comparação com hardware físico.


## Azahar — operação de fragmento e formatos de framebuffer (26/11/2026)

- Arquivos adicionais consultados em `c621eafbf316699c55f4c9c0c689d4e49498d360`: `src/video_core/pica/regs_framebuffer.h` (GPLv2-or-later), `src/video_core/renderer_software/sw_framebuffer.cpp` (GPLv2-or-later), `src/common/color.h` (GPLv2-or-later). A documentação independente consultada foi 3dbrew, páginas GPU/Internal Registers e GPU/External Registers.
- `PicaFragmentOperation::from_register` agora nomeia os seletores Default (0), Gas (1), Reserved (2) e Shadow (3). O dispatcher do Aceris continua executando apenas Default e retorna erro explícito para os outros modos; não houve simulação falsa de Gas/Shadow.
- Blend equation 0–4 permanece mapeada para Add/Subtract/ReverseSubtract/Minimum/Maximum. Os seletores 5–7 foram mantidos como aliases observados de Add conforme a descrição independente 3dbrew; o enum de referência Azahar lista só 0–4, portanto a diferença está registrada como evidência observacional.
- RGB8 aparece no enum e na implementação de framebuffer do Azahar, mas a descrição independente de GPUREG_COLORBUFFER_FORMAT consultada não atribui RGB8 a um valor válido de pixel-size/formato interno. O Aceris mantém rejeição de combinações não confirmadas em vez de inventar o valor de pixel-size. O RGB8 do controlador externo de display é um contrato separado.
- Nenhum código ou tabela de implementação do Azahar foi copiado; foram criados enum e testes Rust originais para o seletor de modo de fragmento.


### Filtros da unidade procedural e limite de mipmapping (26/11/2026)

- Azahar `src/video_core/pica/regs_texturing.h` define seis seletores PROCTEX4 (nearest, linear e quatro combinações com mipmap). O arquivo de implementação `src/video_core/renderer_software/sw_proctex.cpp` (GPLv2-or-later) contém comentário TODO para mipmapping e agrupa esses modos pelas variantes nearest/linear na LUT de cor do nível base.
- Aceris agora expõe `PicaProceduralTextureFilter::from_register`, com cobertura dos seis valores válidos e dos seletores reservados 6–7. A amostragem aplica nearest/linear intranível para todos os filtros reconhecidos, compatível com o fallback observado no renderer software.
- **Limite observado em 26/11/2026, superado no Aceris em 04/12/2026 (ver seção 8.6):** naquele snapshot ainda faltavam seleção de mip level, cálculo de LOD, `min_lod/max_lod`, offsets programáveis e bias. A observação de que o renderer de software do Azahar deixa mipmapping como TODO continua válida; o backend OpenGL da mesma revisão oferece o comportamento de referência que foi implementado separadamente no Aceris.
- Nenhum código-fonte, tabela de implementação ou teste foi copiado; os seletores foram modelados em Rust e cobertos com fixtures próprios.


### SVC — identificadores de sessão auditados (26/11/2026)

- A tabela ARM11 do Aceris agora nomeia `CreateAddressArbiter` (0x21), `ArbitrateAddress` (0x22), `GetSystemInfo` (0x2A) e os três serviços de data cache (0x52–0x54), que antes apareciam como literais no dispatcher.
- Os handlers já existiam e foram mantidos; os testes confirmam os valores numéricos e que esses serviços são encaminhados ao dispatcher de sessão, não tratados pelo dispatcher sem estado.
- A tabela pública 3dbrew lista os mesmos IDs e ABI de alto nível. Valores `GetSystemInfo` não modelados, tipos de address-arbiter não suportados e detalhes físicos de manutenção de cache continuam sendo limites; não responder com valores inventados.


## PICA200 — tabelas restantes de fog e framebuffer (26/11/2026)

- A revisão da tabela GPUREG_TEXENV_UPDATE_BUFFER confirmou os seletores 0 (disabled), 1 (linear fog), 5 (fog via LUT) e 7 (Gas), além dos demais valores reservados. A referência Azahar regs_texturing.h nessa revisão nomeia explicitamente 0, 5 e 7; 3dbrew também documenta o modo 1 e as duas registradoras de fog linear. O Aceris preserva os modos 0/1/5 já implementados e agora expõe PicaFogMode para todos os oito valores do campo. Gas (7) é reconhecido, mas continua fail-closed na avaliação de fragmentos.
- O Azahar regs_framebuffer.h inclui RGB8 como seletor 1 do enum de formato. A descrição independente de GPUREG_COLORBUFFER_FORMAT, porém, lista pixel-size 0/2 e formatos 0, 2, 3 e 4, sem uma combinação interna para RGB8. O Aceris agora tem PicaColorBufferFormatSelector para nomear 0–4 e reservar 5–7; RGB8 é reportado como conhecido, mas continua sem suporte de framebuffer até haver evidência do par pixel-size/formato.
- Testes novos cobrem todos os oito seletores de fog e todos os oito seletores do formato do framebuffer, incluindo rejeição explícita de RGB8 nas combinações atuais.
- Fontes: Azahar src/video_core/pica/regs_texturing.h e regs_framebuffer.h, revisão c621eafbf316699c55f4c9c0c689d4e49498d360 (cabeçalhos individuais GPLv2-or-later); 3dbrew, GPU/Internal Registers, consulta de 26/11/2026. Foram usados valores de campos documentados, sem copiar implementação, testes ou estrutura do código GPL.
- Limite: completar a tabela de seletores não implementa o processamento Gas nem habilita RGB8. Esses comportamentos continuam tarefas separadas, com contratos independentes e validação própria.


## PICA200 — parâmetros do estágio Shadow (26/11/2026)

- Foi identificada a posição de GPUREG_FRAGOP_SHADOW como registrador 0x130: o bloco de framebuffer ocupa 0x100–0x11F, os registradores de Gas ocupam 0x120–0x12F e o parâmetro Shadow vem em seguida. A estrutura pública do Azahar posiciona o mesmo campo após os 16 registradores reservados para Gas.
- A documentação independente 3dbrew descreve bits 0–15 como soma de penumbra scale+bias e bits 16–31 como penumbra scale com sinal invertido; ambos são float1.5.10. O Aceris agora captura as duas metades em PicaShadowState, sem converter o formato fixo/flutuante sem validar a regra de arredondamento.
- Teste próprio usa padrão assimétrico 0xBEEF1234 para verificar extração low/high de 16 bits.
- Limite: a operação de fragmento Shadow (GPUREG_COLOR_OPERATION=3), comparação de shadow map e aplicação de penumbra ainda não estão implementadas. Apenas o registrador de parâmetros é capturado.
- Referência de posição/layout: Azahar src/video_core/pica/regs_framebuffer.h, commit c621eafbf316699c55f4c9c0c689d4e49498d360 (GPLv2-or-later); sem incorporação de código ou estrutura de implementação. Semântica dos bits: 3dbrew GPU/Internal Registers, consultado em 26/11/2026.


## PICA200 — captura do plano de clipping (26/11/2026)

- Adicionados os registradores GPUREG_FRAGOP_CLIP (0x047) e GPUREG_FRAGOP_CLIP_DATA0..3 (0x048–0x04B), conforme a tabela pública 3dbrew GPU/Internal Registers.
- PicaClipPlaneState guarda bit 0 de habilitação e quatro coeficientes float1.7.16 em formato bruto, mascarados para 24 bits. O teste cobre a habilitação e cada uma das quatro palavras com valores diferentes.
- Limite: não há ainda avaliação da equação de clipping durante a rasterização. A captura tipada não é anunciada como suporte funcional do clipping.
- Fonte: 3dbrew, GPU/Internal Registers, sessão de 26/11/2026; mapa de registradores de hardware, sem portar código do Azahar.


## Azahar — kernel ARM11, processo, handles e IPC (26/11/2026)

### Auditoria de licença e revisão consultada

- Repositório de referência: `azahar-emu/azahar`, branch `master`, commit consultado `6d6e846afa7b02f3dd85183a968b40cd1561f700` (26/11/2026). A licença declarada pelo repositório é GPL-3.0.
- Arquivos consultados somente para observação de arquitetura/contratos: `src/core/hle/kernel/kernel.h`, `process.cpp`, `handle_table.cpp`, `memory.cpp`, `svc.cpp`, `client_session.cpp`, `server_session.cpp`, `resource_limit.cpp` e `thread.cpp`. Os cabeçalhos dos arquivos consultados indicam GPLv2-or-later ou GPLv3-or-later, conforme o arquivo.
- Nenhum código-fonte, pseudocódigo, teste, fixture, shader, asset, tradução ou estrutura de implementação do Azahar foi copiado, portado, traduzido ou adaptado ao Aceris. As mudanças do Aceris descritas nesta auditoria são implementações originais em Rust; a comparação registra apenas responsabilidades e contratos observáveis.

### Diferenças arquiteturais relevantes

- No Azahar, o kernel central coordena objetos de processo, lista de processos, gerenciadores de threads por CPU, resource limits, portas e pares de sessões. O processo tem endereço virtual e tabela de handles próprios; terminar um processo também termina suas threads e remove a instância da lista do kernel.
- O handle table do Azahar separa criação, duplicação, fechamento, validação, consulta e limpeza. O Aceris já tem objetos tipados, aliases de handles, objetos aposentados retidos por waiters/owners e identidade estável; os handles atuais são monotônicos e não reutilizados. Não é correto substituir essa política por reuso com geração sem uma mudança completa e testada da ABI.
- A memória do Azahar distingue alocação física por região de FCRAM e gerenciamento de mapeamentos virtuais. O Aceris tem segmentos estáticos, TLS, heap dinâmico esparso, regiões compartilhadas e aliases lineares, mas ainda não representa todo o ciclo de reserva/commit/proteção e nem todos os tipos de resource limit.
- O IPC do 3DS não é somente a chamada síncrona de serviço: o cliente usa o endpoint client-session com `SendSyncRequest`; o servidor aguarda por sessões e requisições com `ReplyAndReceive`, recebendo o command buffer na própria TLS. O kernel transfere dados e descritores entre o espaço do remetente e o do destinatário. No Aceris, portas e endpoints já têm pareamento e ciclo de conexão, mas o transporte genérico por endpoint e namespaces de processos diferentes ainda não existem.
- O Aceris já implementa uma parte considerável do conjunto de objetos de sincronização (thread, event, mutex, semaphore, timer, address arbiter), mas precisa fechar a limpeza abrangente no término do processo e ampliar o accounting dos recursos.

### Contratos independentes usados para conferir o comportamento

- 3dbrew, `Memory Management`: operações FREE=1, RESERVE=2, COMMIT=3, MAP=4, UNMAP=5, PROTECT=6; regiões APP/SYSTEM/BASE e modificador LINEAR=0x10000.
- 3dbrew, `Multi-threading`: processos isolam handles/recursos e as permissões de SVC dependem das capacidades do exheader.
- 3dbrew, `IPC Command Structure`: sessões possuem lado cliente e servidor; SendSyncRequest e ReplyAndReceive são o fluxo de request/reply; tradução de handles e buffers ocorre entre contextos.
- 3dbrew, `SVC`: ReplyAndReceive 0x4F é a chamada genérica atual; 0x4D e 0x4E são variantes marcadas como stubbed nas notas consultadas.

### Conclusão e limites

- Prioridade técnica: concluir resource accounting e operações de memória antes de anunciar memória completa; estabelecer um gerenciador de processos/namespace independente antes de afirmar IPC entre processos; implementar ReplyAndReceive e transporte de descritores como uma única cadeia testável; só então completar os serviços observados no bootstrap de jogos.
- A consulta de Azahar não concede licença para reutilizar sua implementação. O Aceris mantém código próprio em Rust e a política de repositório prevalece sobre qualquer conveniência de desenvolvimento.


## GetSystemInfo e accounting de memória linear (26/11/2026)

- A referência pública 3dbrew, página `SVC`, documenta `GetSystemInfo(s64* out, SystemInfoType type, s32 param)`: tipo 0/parâmetro 1 retorna o uso da região APPLICATION. O parâmetro 0 agrega APPLICATION/SYSTEM/BASE; 2 e 3 isolam SYSTEM e BASE. A página `Kernel ABI` confirma a convenção AAPCS e a necessidade de usar os registradores de argumento corretos.
- O Aceris estava tratando `r1:r2` como resultado de 64 bits e devolvendo zero sem escrever o buffer de saída. Isso contrariava o contrato da syscall e podia fazer o jogo interpretar a região de aplicação como completamente livre.
- Implementação original Rust: SVC 0x2A agora lê `r0` como ponteiro gravável para `s64`, `r1` como tipo e `r2` como parâmetro, grava o uso de memória APPLICATION em little-endian e retorna o Result em `r0`. Neste momento apenas tipo 0/parâmetro 1 é declarado suportado; parâmetros de SYSTEM/BASE e contadores exclusivos do kernel retornam InvalidEnum, pois esses pools ainda não são contabilizados pelo modelo.
- O valor APP é a soma dos segmentos estáticos mapeados (text/ro/data/BSS/stack), regiões dinâmicas (heap e TLS) e FCRAM linear mapeada. A contabilização linear deduplica intervalos físicos sobrepostos, pois o mesmo bloco pode aparecer nos aliases virtuais antigo e novo. Mapeamentos shared não são somados aqui para evitar dupla contagem de aliases/ownership externo; a contabilidade completa de shared memory e dos três pools continua pendente.
- Testes de regressão: escrita do valor de 64 bits no ponteiro de saída; resposta de erro para parâmetros/regiões ainda não modelados; ponteiro de saída inválido; contagem linear sem duplicar uma região física mapeada por dois aliases.
- Referências: https://3dbrew.org/wiki/SVC ; https://3dbrew.org/wiki/Kernel_ABI ; https://3dbrew.org/wiki/Memory_Management ; https://3dbrew.org/wiki/Memory_Allocation .
- Nenhum código, teste, pseudocódigo ou estrutura interna de Azahar foi copiado ou adaptado para esta correção.


## GetProcessInfo — campos de thread count e reserved (26/11/2026)

- A tabela pública de SVC confirma que `GetProcessInfo` usa r1=handle de processo, r2=tipo; retorna Result em r0 e valor de 64 bits em r1:r2. Tipo 7 retorna o número de threads do processo; tipos 6 e 8 são campos documentados como sempre zero. Tipos antigos de accounting físico não são fabricados.
- Aceris agora responde ao tipo 7 a partir do scheduler: conta somente slots ainda alocados cujo estado não é Exited. Threads encerradas continuam retidas quando o ABI exige handles de thread/sinalização de saída, mas deixam de contar como vivas.
- Tipos 6 e 8 retornam zero conforme o contrato documentado; tipos 0–3 e 9–18 continuam falhando com InvalidEnum até existir accounting ou semântica suficiente.
- Teste executa a consulta com a thread principal e uma thread secundária, espera 2; após terminar a secundária, espera 1. Não é ainda um teste de múltiplos processos simultâneos.
- Fonte: 3dbrew, `SVC — GetProcessInfo` (https://www.3dbrew.org/wiki/SVC). Nenhum código do Azahar foi copiado ou adaptado.


## GetResourceLimitCurrentValues — threads e objetos de sincronização (26/11/2026)

- A enumeração pública ResourceLimitType define COMMIT=1, THREAD=2, EVENT=3, MUTEX=4, SEMAPHORE=5, TIMER=6, SHAREDMEMORY=7, ADDRESSARBITER=8 e CPUTIME=9. A estrutura KResourceLimit confirma contadores Current e Max por classe.
- Aceris amplia GetResourceLimitCurrentValues para THREAD e EVENT/MUTEX/SEMAPHORE/TIMER. THREAD usa os contextos ainda mantidos pelo scheduler; objetos de sincronização contam objetos únicos no mapa ativo + aposentado, não handles duplicados.
- Os máximos dessas classes continuam sem suporte, pois categorias/limites do exheader ainda não são representados. Também não há contador confiável de memória compartilhada após desanexar o handle, de arbiters com waiters fora do objeto, nem de CPU time; tipos 7–9 continuam rejeitados. Não inventar defaults nem confundir handles duplicados com novos objetos.
- Testes cobrem objetos, alias duplicado, objeto aposentado retido e SVC que retorna [2 threads, 1 event, 1 mutex, 1 semaphore, 1 timer].
- Referências: libctru svc.h (https://github.com/devkitPro/libctru/blob/master/libctru/include/3ds/svc.h), 3dbrew KResourceLimit (https://3dbrew.org/wiki/KResourceLimit). Nenhum código do Azahar foi copiado.


## CSND — protocolo e modelo de canais (26/11/2026)

- **Pergunta técnica:** formato da lista de comandos do `csnd:SND`, layout do estado compartilhado e semântica de timer/formatos/loop dos canais.
- **Fontes:** 3dbrew "CSND Services" e "CSND Registers"; libctru `csnd.h` (macros de timer e volume); Azahar, GPLv3, revisão `6d6e846afa7b02f3dd85183a968b40cd1561f700`, arquivos `src/audio_core/csnd.h`, `src/audio_core/csnd.cpp`, `src/core/hle/service/csnd/csnd_snd.cpp`, consulta somente leitura em 26/11/2026.
- **Entendimento:** comando de 0x20 bytes (`next` u16, `id` u16, `finished` u8, seis parâmetros u32 a partir de +8); fim de lista 0xFFFF; estado por canal de 0xC bytes na ordem dos canais adquiridos; período = 0x10000 − registrador de 16 bits, com 2048 ticks por amostra de saída; PCM8 é escalado por 256; IMA-ADPCM decodifica nibble baixo primeiro.
- **Implementado independentemente:** `crates/aceris-core/src/csnd.rs` e o despachante em `system.rs`, com testes próprios.
- **Confiança:** média. Concorda entre 3dbrew, libctru e Azahar; não verificado em hardware.


## Referências de otimização: Black-Android e PPSSPP (27/11/2026)

- **Pergunta técnica:** quais técnicas de projetos de alto desempenho em PC e celular se aplicam ao Aceris em aparelhos fracos.
- **Black-Android** (https://github.com/RanggaCasper/Black-Android/releases, consultado em 27/11/2026). Só a página de releases foi lida; nenhum código foi lido. Nenhuma licença declarada, então vale como referência conceitual apenas.
  - É uma recompilação estática (XboxXBE-Recomp) do jogo Black de Xbox, não um emulador.
  - Técnicas citadas: renderer Vulkan 1.1 com timeline semaphores, cache de shaders em disco, escala de resolução interna de 20–200%, FPS desbloqueado e V-Sync configurável.
  - **Lição para o Aceris:** traduzir o código do convidado uma vez e reutilizar. Isso equivale ao nosso cache de decodificação, depois cache de blocos, IR e JIT. Também confirma: backend de GPU acelerado, cache de shaders persistente e escala de resolução como opção do usuário. Recompilação estática não se aplica a homebrews arbitrários.
- **PPSSPP** (https://github.com/hrydgard/ppsspp, GPLv2+). Conceitos públicos, sem copiar código:
  - "decodificar uma vez, despachar muitas", base do `cpu/decode_cache.rs`;
  - interpretador IR antes do JIT;
  - cache de texturas e de decodificadores de vértice;
  - frameskip e velocidade apenas como opções, nunca padrão.
- **Aplicado até agora** (implementação própria, medida por callgrind):
  - cache de decodificação;
  - memória rápida opcional ("Modo Desempenho");
  - D-cache indexado por conjunto;
  - monitores exclusivos só para grânulos observados;
  - rejeição rápida do MPCore.
  - Frame-sonda no modo preciso: 1,865G → 0,807G instruções de host.
- **Confiança:** alta para os conceitos; nenhum detalhe interno de terceiros foi usado.


## 9. ControlMemory — reserva virtual e limites de evidência (28/11/2026)

**Pergunta técnica:** quais operações e estados de memória fazem parte do ABI público de `svcControlMemory`, e o que é possível afirmar sobre a disponibilidade real de `MEMOP_RESERVE`?

**Fontes consultadas:**

- **libctru** — [repositório](https://github.com/devkitPro/libctru), arquivo `libctru/include/3ds/svc.h`, revisão do arquivo `0cbae436c860e816f21bb01549f745d3dc16537b`, commit do arquivo em 15/05/2023. A licença declarada no README do projeto é uma licença permissiva estilo zlib; o cabeçalho consultado não contém uma licença separada. O arquivo enumera `MEMOP_FREE=1`, `MEMOP_RESERVE=2`, `MEMOP_ALLOC=3`, `MEMOP_MAP=4`, `MEMOP_UNMAP=5`, `MEMOP_PROT=6`, seletores de região e estados `MEMSTATE_RESERVED=1`, `MEMSTATE_PRIVATE=5`, `MEMSTATE_SHARED=6`.
- **Azahar** — [repositório](https://github.com/azahar-emu/azahar), arquivo `src/core/hle/kernel/svc.cpp`, revisão `c9e1e946a0b5d30a58ae14dee83c1f203a49622d`, commit do arquivo em 06/10/2026. A licença do repositório é GNU GPL-3.0 conforme `LICENSE.txt`; o arquivo consultado não apresenta cabeçalho de licença próprio. Na definição local de operações, o comentário diz que `MEMOP_RESERVE` parece não ser suportado pelo kernel; no dispatcher observado, o tratamento explícito fica em FREE, COMMIT/ALLOC, MAP, UNMAP e PROTECT, com operações desconhecidas rejeitadas. Este é um registro de comportamento de uma implementação de referência, não prova definitiva do hardware.
- **3dbrew** — [Memory Management](https://3dbrew.org/wiki/Memory_Management), documentação comunitária não oficial consultada em 28/11/2026. A tabela lista os códigos de operação e estados, mas a própria tabela não demonstra que a operação RESERVE seja aceita por todos os kernels/firmwares.

**Conclusão e nível de confiança:** o ABI público documenta o identificador 2 e o estado RESERVED, mas há evidência divergente sobre se o SVC de usuário realmente aceita a operação em um kernel de produção. Classificação: **E2 para os valores enumerados; H para a semântica operacional de RESERVE no hardware**. Não tratar a enumeração de libctru como confirmação de que jogos comerciais chamam ou conseguem usar a operação.

**Contrato experimental implementado no Aceris:** o modelo atual aceita RESERVE somente no heap APPLICATION, com endereço e tamanho alinhados a 4 KiB e `addr1=0/permissions=0`; QueryMemory reporta RESERVED sem permissão de leitura/escrita. Um ALLOC subsequente só converte a reserva se base e tamanho coincidirem exatamente; commit parcial, region SYSTEM/BASE e flags de região permanecem sem suporte. FREE libera uma reserva exata. O estado é serializado no formato de memória do processo v3; versões anteriores são lidas como regiões dinâmicas PRIVATE. Isso deve ser considerado um **modelo experimental do Aceris**, não uma afirmação de equivalência ao kernel físico.

**Testes Aceris derivados independentemente:** `control_memory_reserves_commits_and_frees_application_heap` cobre a transição SVC reserva → commit → acesso RW → FREE e a variação de RESLIMIT_COMMIT; `process_memory_snapshot_round_trips_static_heap_and_shared_aliases` também cobre a persistência de uma reserva. A CI precisa confirmar esses testes e a validação manual em hardware ainda está pendente.

**Limitações em aberto:** verificar em firmware/hardware legítimo se RESERVE é aceito, quais condições/retornos se aplicam e se a implementação do Aceris deve rejeitá-lo por fidelidade; definir semântica correta para commit parcial; estudar o significado real dos seletores de região para processos especiais sem generalizar o comportamento do loader para aplicações normais.

**Regra de independência:** nenhuma implementação, trecho de código, teste, fixture, asset ou estrutura interna foi copiada dos projetos consultados. As referências foram usadas apenas para confrontar nomes públicos de ABI e registrar uma divergência de comportamento.


## 10) Limite de prioridade de threads do processo APPLICATION (29/11/2026)

**Pergunta técnica:** `SVC CreateThread` (0x08) e `SVC SetThreadPriority` (0x0C) devem limitar a prioridade que uma aplicação pode solicitar de acordo com o `ResourceLimit` do processo, além de validar o intervalo numérico global?

**Referências consultadas:**

- **libctru** — `libctru/include/3ds/svc.h`, revisão `0cbae436c860e816f21bb01549f745d3dc16537b` (15/05/2023), licença permissiva zlib-style. A documentação de `svcCreateThread` e `svcSetThreadPriority` informa que, para aplicações userland, o intervalo permitido é `[0x18, 0x3F]` e que valores numéricos menores representam prioridades mais altas.
- **3dbrew / documentação comunitária** — [Multi-threading](https://docs.mikage.app/Multi-threading/), consultada em 29/11/2026. A seção Threads confirma o intervalo userland `0x18..0x3F`; a descrição de CreateThread informa o intervalo bruto `0x00..0x3F` e o resultado `0xE0E01BFD` para valores fora dele. As duas restrições são compatíveis: o primeiro é o limite do processo de aplicação, o segundo é o intervalo que o kernel consegue representar.
- **Azahar** — `src/core/hle/kernel/svc.cpp`, revisão `c9e1e946a0b5d30a58ae14dee83c1f203a49622d` (06/10/2026), licença GNU GPL-3.0. A implementação consultada valida o intervalo bruto e compara a prioridade solicitada com `ResourceLimitType::Priority` tanto em CreateThread como em SetThreadPriority; uma classe de processo privilegiada pode ter uma exceção em CreateThread. `src/core/hle/kernel/errors.h` define `ResultNotAuthorized` (0xD9001BEA). Essa fonte foi usada somente para confrontar semântica e códigos de resultado; nenhum código, estrutura ou teste foi copiado.

**Conclusão e nível de evidência:** os nomes/ABIs e o intervalo `0x00..0x3F` têm evidência E2; o limite de aplicação `0x18` tem evidência E2 convergente em libctru e documentação comunitária. A relação entre esse limite e o ResourceLimit do processo é corroborada pela implementação de referência, mas ainda não foi medida diretamente em hardware nesta sessão. Não generalizar a regra de aplicação para processos de sistema/BASE.

**Contrato Aceris para o processo APPLICATION atual:** o perfil Old 3DS informa `ResourceLimit PRIORITY = 0x18`. Os SVCs CreateThread e SetThreadPriority agora rejeitam valores fora de `0..=0x3F` com `RESULT_OUT_OF_RANGE` (0xE0E01BFD) e recusam prioridades numericamente menores que 0x18 com `RESULT_NOT_AUTHORIZED` (0xD9001BEA). O valor de limite exposto por GetResourceLimitLimitValues usa a mesma constante aplicada pelos dois SVCs. A API interna do escalonador permanece genérica em `0..=0x3F`; a política é aplicada na fronteira SVC do processo guest.

**Testes Aceris adicionados:** `create_thread_enforces_application_priority_limit_and_range`, `set_thread_priority_enforces_application_priority_limit_and_range` e `get_and_set_thread_priority_use_the_documented_register_abi`. A integração de CreateThread com stack no heap usa o limite exato 0x18; os testes verificam que valores abaixo do limite não criam thread nem consomem TLS e que valores acima de 0x3F retornam OutOfRange.

**Limitações em aberto:** o Aceris ainda modela apenas um processo APPLICATION com teto 0x18 fixo no perfil. Não há ainda limites de prioridade derivados do exheader por processo, processos de sistema/BASE, nem a exceção privilegiada `no_thread_restrictions`. A política deve ser substituída por dados do processo quando o gerenciador multi-processo e a leitura integral dos limites forem implementados. Nenhuma execução de homebrew em hardware real foi feita nesta etapa.

**Regra de independência:** as referências foram utilizadas para identificar valores públicos de ABI e confrontar resultados observados; a implementação, os testes e a organização interna do Aceris permanecem originais e em Rust.


## 11) Processor ID -1 em CreateThread (29/11/2026)

**Pergunta técnica:** como o SVC `CreateThread` deve interpretar `processor_id = -1` (“qualquer processador”) quando o emulador ainda disponibiliza somente um core ARM11 de aplicação?

**Referências consultadas:**

- **libctru** — `libctru/include/3ds/svc.h`, revisão do arquivo `682760092df98b3833de46c8e1a8672bf420076d`; commit público `0cbae436c860e816f21bb01549f745d3dc16537b` (15/05/2023), distribuição sob licença permissiva zlib-style. A documentação de `svcCreateThread` descreve `processor_id` como inteiro assinado: IDs a partir de zero designam processadores; `-1` significa todos os CPUs e `-2` significa obter o padrão do ExHeader.
- **Mikage / documentação comunitária 3DS** — [Multi-threading](https://docs.mikage.app/Multi-threading/), consultada em 29/11/2026. Corrobora os valores especiais `-1` e `-2` e a natureza de processador padrão definida pelo processo.

**Conclusão e nível de evidência:** a codificação pública do argumento `processor_id` tem evidência E2. Isso não implica que o Aceris possua vários processadores guest ou que possa executar threads simultaneamente em mais de um core. A implementação precisa traduzir o pedido “qualquer processador” para o conjunto de CPUs que o próprio emulador realmente disponibiliza.

**Contrato Aceris no modelo atual:** `APPLICATION_PROCESSOR_ID = 0` identifica o único core ARM11 de aplicação emulado; `ALL_PROCESSORS_ID = -1` e `DEFAULT_PROCESSOR_ID = -2` são aceitos e resolvidos para esse core 0. `ThreadInfo.processor_id` registra o destino efetivo, não o valor especial solicitado pelo guest. Outros IDs, incluindo o core de sistema 1, continuam rejeitados com `UnsupportedProcessorId`; o Aceris não finge suportar multicore.

**Testes Aceris adicionados:** `all_processor_id_resolves_to_the_only_emulated_core` verifica a resolução no scheduler; `control_memory_heap_can_supply_a_secondary_thread_stack` agora executa o SVC `CreateThread` guest com `r4 = 0xFFFFFFFF` (s32 -1) e verifica que o thread criado recebe `processor_id = 0`. `default_processor_id_resolves_to_the_application_core` mantém a cobertura de `-2`; `rejects_unavailable_processor_ids` continua cobrindo um ID físico não modelado.

**Limitações em aberto:** `-2` ainda resolve para core 0 por fallback, pois o ExHeader do processo não fornece ainda uma configuração de processador ideal integrada ao scheduler. Não há múltiplos cores guest, afinidade por thread, preempção multicore nem validação de requisitos New 3DS para IDs 2/3. A aceitação de -1 neste caso cobre apenas o contrato de processo APPLICATION no emulador single-core.

**Regra de independência:** foram consultados somente nomes e semântica do ABI público. O mapeamento para o único core, o código Rust e os testes do Aceris foram desenvolvidos independentemente; nenhum código ou estrutura da libctru ou de outro emulador foi copiado.


## 12) Ideal processor e affinity mask do ExHeader (29/11/2026)

**Pergunta técnica:** como `CreateThread(processor_id = -2)` deve selecionar o processador padrão do processo e como preservar a informação de afinidade quando o scheduler ainda é single-core?

**Referência consultada:**

- **3dbrew** — [NCCH / Extended Header](https://www.3dbrew.org/wiki/NCCH/Extended_Header), consultado em 29/11/2026, documentação comunitária não oficial. O ExHeader possui SCI (0x200 bytes) e ACI (0x200 bytes). Dentro do ACI, ARM11 Local System Capabilities ocupa 0x000–0x16F; `Flag0` está no offset ACI `0x0E`. Os bits 0–1 representam *ideal processor*; bits 2–3 representam *affinity mask*; bits 4–7 representam Old-3DS system mode. O mesmo documento distingue o ideal processor do ExHeader (índice) da representação correspondente como máscara no AccessDesc.
- **libctru** — `libctru/include/3ds/svc.h`, revisão consultada na etapa anterior (`682760092df98b3833de46c8e1a8672bf420076d`), licença permissiva zlib-style. A documentação do `svcCreateThread` define `processor_id = -2` como o processador padrão do ExHeader e `-1` como qualquer processador permitido.
- **Azahar** — `src/core/file_sys/ncch_container.h`, revisão consultada em 29/11/2026, licença GNU GPL-3.0. A struct pública tipa os mesmos subcampos de Flag0 em bits 0–1 e 2–3. Foi usada apenas para confirmar os nomes/campos do layout público; nenhuma implementação foi copiada.

**Conclusão e nível de evidência:** os offsets e bitfields têm evidência E2 na documentação comunitária e concordância estrutural da referência de software. Esta evidência não demonstra que o Aceris já implemente a validação integral do AccessDesc nem que possua scheduler para os processadores 1–3.

**Contrato Aceris:** `NcchExtendedHeader::ideal_processor_id()` e `affinity_mask()` decodificam os dois campos a partir de `access_control_info[0x0E]`. `Arm11CodeAddressSpace` preserva o ideal processor do NCCH; 3DSX, que não possui ExHeader, usa 0. No SVC `CreateThread`, `processor_id = -2` é substituído pelo ideal processor do processo. A scheduler atualmente só suporta `APPLICATION_PROCESSOR_ID = 0`: valor 0 funciona; um ideal processor não modelado é rejeitado, sem fallback silencioso para CPU 0. `processor_id = -1` continua representando todos os processadores emulados, que neste momento contém somente CPU 0.

**Testes Aceris:** `parses_ideal_processor_and_affinity_mask_from_access_control_flag0` confere ambos os subcampos. `create_thread_default_processor_id_uses_exheader_ideal_processor` executa o SVC raw com `-2`: ExHeader ideal 0 cria a thread no core 0; ideal 1 é rejeitado porque esse core não está emulado.

**Limitações abertas:** `affinity_mask()` é somente decodificado/exposto; não é usado para selecionar ou restringir CPUs. O caminho `processor_id = -1` também não consulta a máscara ainda. As regras de compatibilidade entre ideal processor, affinity mask, AccessDesc e processador disponível devem ser completadas junto do scheduler multicore e da validação integral do ExHeader/AccessDesc. O código não declara suporte a CPUs 1–3, MPCore guest ou agendamento inter-core.

**Regra de independência:** somente formato público, offsets, bitfields e contrato SVC foram confrontados. O parser, a passagem de metadados, a integração do SVC e os testes do Aceris foram implementados independentemente em Rust; nenhum código de Azahar/libctru foi copiado.


## PICA200 — separação entre depth transform e modo Z/W (30/11/2026)

**Problema encontrado:** o decode anterior tratava `0x06D` como seletor Z/W e sempre aplicava os valores de escala/offset. Isso ignorava o enable independente da transformação.

**Referência independente:** 3dbrew, [GPU/Internal Registers](https://www.3dbrew.org/wiki/GPU/Internal_Registers), consultado em 30/11/2026. A tabela identifica `GPUREG_DEPTHMAP_TRANSFORM_ENABLE` em `0x04C`, escala em `0x04D`, offset em `0x04E`, e descreve a regra sem transformação como `depth = -z/w`. A mesma documentação distingue o modo Z/W: W-buffer multiplica o resultado por clip-space `w`; Z-buffer mantém o valor transformado.

**Implementação Aceris:** `Pica200::depth_state()` agora lê o bit 0 de `0x04C` separadamente. Quando está desligado, retorna escala efetiva `-1.0` e offset `0.0`, sem consumir os registradores programados; quando ligado, decodifica os dois float24. O bit 0 de `0x06D` continua selecionando W/Z. `REG_DEPTHMAP_ENABLE` foi preservado como alias compatível para `REG_DEPTHMAP_MODE`.

**Regressão adicionada:** `decodes_guest_depth_transform_enable_and_z_w_modes` cobre a transformação desabilitada, habilitada e novamente desabilitada, além da seleção independente entre W-buffer e Z-buffer.

**Limites:** a regressão é sintética. Ainda é necessário comparar cenas com transformação ativa/inativa em hardware 3DS e validar o comportamento em títulos reais; isso não conclui o rasterizador PICA nem o backend GPU host.


## 8. Auditoria de referência do Azahar — 04/12/2026

**Referência:** [Project Azahar](https://github.com/azahar-emu/azahar), branch `master`, revisão `e1dc327f9cac186b2cf37d6fc9ef59db98613998`.

**Licenças identificadas nos arquivos consultados:** o arquivo `LICENSE.txt` na raiz declara GNU GPL versão 3. Os cabeçalhos de `src/audio_core/csnd.cpp`, `src/core/hle/service/csnd/csnd_snd.cpp` e `src/audio_core/dsp_interface.cpp` indicam GPLv3. Os cabeçalhos de `src/video_core/pica/regs_lighting.h` e `src/video_core/pica/regs_pipeline.h` indicam GPLv2. As conclusões abaixo são registros técnicos; nenhum código-fonte foi copiado para o Aceris.

### 8.1 CSND

A inspeção de `src/audio_core/csnd.cpp` e `src/core/hle/service/csnd/csnd_snd.cpp` confirma os seguintes alvos de comportamento para o modelo CSND:

- 32 canais de áudio e dois canais de captura.
- Reprodução PCM8, PCM16 e IMA-ADPCM; o caminho PSG square/noise permanece sem síntese no Azahar consultado.
- O período mínimo modelado para o timer é `0x42`; cada amostra de saída corresponde a 2.048 ticks do timer de canal.
- O volume máximo é `0x8000` em ponto fixo 1.15.
- A rampa usa 40 incrementos. O serviço agenda quatro atualizações separadas por 200 µs e fecha o ciclo em 1.666 µs; o intervalo após a quarta atualização é, portanto, 1.066 µs.
- O estado IMA-ADPCM, o endereço/limite do bloco, o loop, a interpolação e o estado de hold precisam permanecer consistentes ao iniciar, pausar, finalizar ou reiniciar um canal.
- A captura continua sem implementação funcional nessa referência e não deve ser considerada concluída no Aceris apenas porque a estrutura de controle está modelada.

O Aceris implementa esses comportamentos em Rust. O agendamento de fade foi ajustado para preservar intervalos fracionários de amostra entre chamadas de renderização e recebeu um teste próprio para os três intervalos curtos e a espera até o tick de 1.666 µs. Ainda requer validação comparativa em hardware 3DS.

### 8.2 Mistura DSP e CSND

`src/audio_core/dsp_interface.cpp` documenta o modelo de duas linhas de áudio do console: DSP e CSND são produzidos separadamente e combinados na saída. A referência também evidencia a importância de sincronizar as duas cadências, limitar o backlog e evitar que áudio antigo permaneça atrasado durante pausas ou stalls.

No Aceris, `System::take_audio_samples` já combina os buffers DSP/CSND, e o ciclo de frame avança o CSND pelo tempo virtual. Permanecem necessários ensaios com áudio contínuo, divergência de relógios, pause/resume, fila cheia e simultaneidade entre os dois produtores. O mecanismo do Azahar orienta os casos a verificar, não determina por si só a solução interna do Aceris.

### 8.3 PICA200: registradores de iluminação e pipeline

A revisão dos arquivos `regs_lighting.h` e `regs_pipeline.h` fornece uma lista de referência para validar os campos de registradores de iluminação, configuração de LUT, seleção de fontes de luz, atributos de vértice, formatos, índices, topologia e gatilhos de desenho. Esses campos devem ser conferidos contra a descrição pública do hardware e contra os snapshots de registradores que o Aceris já implementa.

A estrutura de um registrador ou a presença de um campo no Azahar não prova que todos os valores e efeitos estejam corretamente compreendidos. Cada grupo deve ganhar testes de codificação/decodificação, casos reservados, efeitos sobre o pipeline e cenas determinísticas próprias.

### 8.4 Limite da referência

A implementação do Azahar também contém simplificações e recursos não emulados. A ausência de síntese PSG e de captura no CSND é explicitamente indicada nos arquivos consultados. Portanto, paridade com o Azahar deve ser distinguida de precisão integral do hardware; itens que não existam ou estejam incompletos nessa referência precisam de documentação do 3DS, investigação adicional e testes próprios.


### 8.5 Iluminação e máscaras de sombra PICA200

Na revisão `e1dc327f9cac186b2cf37d6fc9ef59db98613998`, foram consultados `src/video_core/renderer_software/sw_lighting.cpp` e `src/video_core/pica/regs_lighting.h`; ambos declaram GPLv2 nos cabeçalhos. A inspeção confirma o contrato funcional das máscaras de sombra da iluminação:

- A configuração habilita o recurso, seleciona uma das quatro unidades de textura e pode inverter RGBA.
- A máscara RGB pode afetar separadamente a contribuição difusa direta e a contribuição especular de cada luz.
- A máscara alpha pode afetar separadamente o alpha primário e secundário quando esses canais estão habilitados.
- O registrador de desativação por luz permite excluir luzes individuais do efeito de sombra.
- A contribuição ambiente da luz não deve ser confundida com a contribuição difusa direta mascarada.

O Aceris passou a capturar a unidade de textura selecionada, encaminhar seu RGBA ao avaliador de iluminação e aplicar os quatro grupos de controles em Rust. Testes próprios verificam máscara difusa preservando ambiente, máscara especular, alpha com inversão, seleção da unidade 3 e desativação por luz. Isso é evidência sintética E3; comparação com PICA200 físico continua pendente.


### 8.6 Textura procedural PICA200: mipmaps e LOD

**Referência:** Azahar na revisão `e1dc327f9cac186b2cf37d6fc9ef59db98613998`. Foram consultados:

- `src/video_core/pica/regs_texturing.h` — GPLv2 no cabeçalho; descreve o filtro procedural, os campos de min/max LOD, largura e offsets dos quatro primeiros níveis, além dos bytes de bias.
- `src/video_core/shader/generator/glsl_fs_shader_gen.cpp` — GPLv3 no cabeçalho; o caminho de shader OpenGL calcula o nível de detalhe com derivatives de tela, largura da LUT e bias, limita o resultado à faixa configurada, seleciona os níveis e combina dois níveis quando o filtro pede interpolação entre mipmaps.
- `src/video_core/renderer_software/sw_proctex.cpp` — GPLv2 no cabeçalho; o rasterizador de software mantém a amostragem no nível zero e identifica o mipmapping como pendente. Portanto, a capacidade observada no Azahar depende do backend OpenGL; ela não está presente no caminho de software consultado.

**Contrato técnico aplicado ao Aceris:**

- Os três valores de coordenadas enviados pelo vertex shader são interpolados em perspectiva. O rasterizador já fornece barycentrics do pixel atual e dos vizinhos horizontal/vertical; os derivatives da coordenada escolhida por PROCTEX são derivados desses três pontos.
- Antes da estimativa, a unidade procedural usa o valor absoluto das coordenadas. O footprint por eixo considera o maior módulo entre os derivatives horizontal e vertical.
- O bias dos registradores PROCTEX0/PROCTEX4 é reconstruído como binary16. A estimativa combina largura da LUT, módulo do bias e soma dos footprints U/V; bias zero mantém LOD zero.
- A faixa efetiva usa o mínimo configurado e o máximo limitado ao último nível endereçável pelo seletor. A configuração inválida é rejeitada em vez de ler fora da LUT.
- Os offsets dos níveis 0–3 vêm dos quatro bytes de PROCTEX5. O caminho OpenGL consultado usa offsets fixos `0xF0`, `0xF8`, `0xFC` e `0xFE` para os níveis 4–7.
- Os modos mip-nearest selecionam o nível inteiro mais próximo. Os modos mip-linear fazem a amostragem nos dois níveis adjacentes e interpolam os resultados. O seletor nearest/linear continua governando a amostragem dentro de cada nível.
- A unidade de alpha separado continua usando sua própria curva de mapeamento, sem passar pela LUT de cor RGB.

**Implementação Aceris:** `PicaProceduralTextureSampler` agora captura o bias, estima LOD, seleciona níveis e respeita offsets e larguras por nível. `PicaFragmentVaryings` carrega o LOD procedural calculado pelo caminho de derivatives, e `PicaFragmentPipeline` o entrega ao sampler quando o rasterizador cobre pixels reais. Chamadas sem derivatives usam LOD bruto zero, ainda sujeito aos limites min/max programados.

**Testes próprios adicionados:** seleção de nível por offset, interpolação entre níveis, faixa min/max do LOD, estimativa de LOD a partir de derivatives e integração do resultado pelo pipeline TEV. Esses testes são evidência sintética E3; ainda falta comparação de imagens com hardware 3DS e confirmação visual em jogos que usem a textura procedural com mipmapping.

**Limite importante:** o Azahar não é uma referência de confirmação física para esse comportamento. O software renderer consultado não implementa mipmapping; a implementação do Aceris segue o comportamento observável do shader OpenGL de referência e precisa de validação independente em hardware.


### 8.7 GAS volumétrico PICA200 — limite de evidência

**Referências consultadas em 04/12/2026:**

- [3dbrew — GPU/Internal Registers](https://3dbrew.org/wiki/GPU/Internal_Registers), documentação independente E2: descreve os campos de `GAS_ATTENUATION`, `GAS_ACCMAX`, `GAS_ACCMAX_FEEDBACK`, `GAS_DELTAZ_DEPTH`, os parâmetros de iluminação planar/view e a LUT GAS de 16 entradas (metade RGB signed e metade RGB unsigned).
- [Zitrus — PICA200](https://zitrus.gasinfinity.dev/docs/3ds/pica200/), documentação técnica independente E2: registra que ainda não há demonstração conhecida de renderização de objetos gasosos com as primitivas fornecidas pelo PICA200.
- Azahar `src/video_core/shader/generator/glsl_fs_shader_gen.cpp`, revisão `e1dc327f9cac186b2cf37d6fc9ef59db98613998`, GPLv3 no cabeçalho: o modo Gas chama `WriteGas`, mas o próprio gerador declara a funcionalidade não implementada e encerra a geração do shader para esse caminho.

**Conclusão:** os campos e registradores conhecidos são suficientes para testar o parser, FIFO, valores float/fixed e o estado de feedback — trabalho que o Aceris já possui parcialmente. Eles não definem, por si só, a função de densidade, a acumulação por pixel, a atenuação e a mistura final na ordem exata do hardware. Nem a referência Azahar nem a fonte técnica Zitrus fornecem atualmente uma implementação validada de ponta a ponta para completar essa etapa.

**Diretriz:** manter GAS explicitamente incompleto; não simular um efeito visual arbitrário como se fosse compatível com o 3DS. O avanço deve vir de evidência adicional (descrição independente mais completa, experimento de hardware ou amostra guest reproduzível) e de testes próprios que distingam plain/depth density, comparação depth, feedback e LUT.

### 8.8 Geometry shader PICA200: modos de entrada, emissão e integração DRAW

**Referência:** Azahar na revisão `e1dc327f9cac186b2cf37d6fc9ef59db98613998`. Foram consultados `src/video_core/pica/geometry_pipeline.cpp`, `src/video_core/pica/shader_unit.cpp`, `src/video_core/pica/shader_unit.h` e `src/video_core/pica/regs_pipeline.h`; todos os arquivos consultados declaram GPLv2 no cabeçalho.

**Contrato observado no Azahar:**

- **Point:** agrupa as saídas do VSH até preencher a quantidade de atributos exigida pelo GSH; o registrador de entrada do GSH é selecionado pelo mapa de permutação. Ao completar o grupo, o shader é chamado.
- **VariablePrimitive:** o primeiro índice de cada grupo é um marcador de quantidade, não um índice de vértice. Esse valor é publicado em c0. As primeiras entradas (main vertices) entregam todos os atributos do VSH; as entradas restantes entregam apenas o primeiro atributo, normalmente posição.
- **FixedPrimitive:** recebe um número fixo de vértices por execução, com stride e início configuráveis no banco c0–c95 do GSH.
- **EMIT/SETEMIT:** SETEMIT escolhe o slot de saída (0–2), se o próximo EMIT fecha uma primitiva e a inversão de winding. Cada EMIT copia os registradores o selecionados para o slot. Quando o bit de emissão de primitiva está ativo, os três slots são enviados ao próximo estágio. Os slots persistem entre primitivas.
- A unidade GSH alterna dois bancos de registradores de saída a cada EMIT; essa alternância faz com que registradores não reescritos possam reter valores de dois EMITs atrás. O cabeçalho do Azahar registra essa característica como observada em hardware real.

**Estado anterior encontrado no Aceris:** já existiam snapshots dos registradores GSH, execução das instruções EMIT/SETEMIT, o emissor de três slots e rotas de preparação para Point/FixedPrimitive/VariablePrimitive. Porém, `PicaFragmentRenderSession::draw` chamava sempre `Pica200::shade_draw_at_registered_entrypoint`, e `Pica200::shade_draw` tentava montar triângulos comuns antes de consultar o modo de primitiva. Assim, GeometryPrimitive era recusada no caminho normal DRAW apesar de as APIs diretas de GSH existirem.

**Correção em 04/12/2026:** `Pica200::shade_draw` agora verifica GeometryPrimitive antes da montagem comum e encaminha a requisição ao programa GSH atual, respeitando o modo de entrada selecionado. Como o renderizador de fragmentos já utiliza `shade_draw_at_registered_entrypoint`, essa é a mesma rota usada pelo consumidor normal do draw. Foi acrescentado o teste `registered_draw_entrypoint_routes_geometry_primitives_through_the_gsh`, que carrega VSH/GSH por registradores, percorre a entrada pública de draw e confirma a emissão de um triângulo. Os testes existentes de FixedPrimitive e VariablePrimitive continuam cobrindo as rotas de buffer/uniformes de modo direto.

**Limitações ainda abertas:** a nova regressão cobre o modo Point pelo entrypoint público, mas não substitui um teste completo com um jogo real que carregue o GSH e envie o draw por uma command list GSP. FixedPrimitive e VariablePrimitive ainda precisam de testes pelo mesmo entrypoint público e de cenas reais. A alternância dos bancos, ordem de saída, winding, limites de primitivas e mapeamentos de atributos continuam sem comparação visual em hardware 3DS. Não declarar compatibilidade de jogos com geometry shader até completar essas validações.