# Integração e consolidação do núcleo Azahar-RF

**Objetivo final:** um único núcleo de emulação Aceris, baseado no código C++ do Azahar-RF, com implementações próprias Aceris incorporadas onde elas acrescentarem valor técnico. Não manter dois emuladores executando em paralelo.

## Fonte canônica importada

O repositório completo [rfandango/azahar-rf](https://github.com/rfandango/azahar-rf) está referenciado em `vendor/azahar-rf`, fixado em:

`c6b535df8e9e157a91fa0f82ff7ab5872749cd73`

Azahar-RF já contém o código-base do Azahar. Portanto, não serão colocadas duas cópias do mesmo núcleo no Aceris. O fork mantém C++, seu histórico, cabeçalhos e licenças. Inicialização do fonte:

~~~sh
git submodule update --init --recursive
~~~

A revisão é marcada pelo upstream como experimental e voltada especialmente a mudanças no Android/Adreno. A base Azahar continua sendo a maior parte do núcleo. A comparação entre `master` e `experimental` consultada em 20/12/2026 mostrou 229 commits exclusivos de `experimental` e 7 exclusivos de `master`; por isso a revisão deve permanecer fixada e ser revisada antes de qualquer atualização.

## O que significa “um único núcleo”

`Core::System` do Azahar-RF será o único proprietário da sessão guest. Isso inclui ARM11, memória, kernel, processos, threads, SVC, IPC, serviços HLE, loaders, PICA/GPU, DSP/áudio e saves. O Aceris não deve iniciar em paralelo seu próprio CPU ARM11 ou outro estado PICA para executar o mesmo jogo.

As implementações originais Aceris não serão descartadas. Elas serão comparadas e portadas para os subsistemas equivalentes do Azahar-RF quando forem corretas e agregarem recursos, desempenho ou fidelidade. Os testes guest-authored existentes devem ser convertidos em regressões do runtime único. A interface de usuário, launcher, biblioteca, preferências, mapeamento de controle e UX Aceris podem permanecer em Rust, como frontend.

Consulte [UNIFIED_CORE_ARCHITECTURE.md](UNIFIED_CORE_ARCHITECTURE.md) para o mapa de módulos e critérios de aceitação.

## Negociação de opções e callbacks de áudio

A ponte declara compatibilidade com Libretro Core Options V0, captura o array
`retro_variable` enviado por `RETRO_ENVIRONMENT_SET_VARIABLES` e conserva
cópias próprias dos valores padrão. Consultas `GET_VARIABLE` recebem ponteiros
para essas cópias estáveis. Não anuncia suporte V1/V2 enquanto não implementar
os respectivos contratos de estruturas. O callback de áudio de amostra única
e o callback de lote são ambos acumulados em PCM estéreo, com limite de memória.

Isso corrige o comportamento anterior em que a ponte dizia suportar Options V2,
mas descartava as definições e falhava em todas as consultas `GET_VARIABLE`.
Ainda não há controles da interface Aceris para sobrescrever dinamicamente essas
opções.

## Ponte adicionada anteriormente

O crate `aceris-azahar-bridge` e o alvo `azahar_libretro` são uma primeira fronteira de validação C++/Rust. Eles carregam uma instância do `Core::System` do Azahar por Libretro. Essa ponte não funde os subsistemas próprios Aceris e não deve ser confundida com a arquitetura final.

O executável `aceris-azahar-probe` é somente uma sonda de integração para receber callbacks. A arquitetura final não é uma tela de escolha entre dois núcleos. A migração da sessão normal desktop/Android para o runtime unificado e o transplante de diferenciais Aceris continuam como trabalho ativo.

## Validação da ponte atual

Build host:

~~~sh
git submodule update --init --recursive
tools/build-azahar-rf-libretro.sh --host
~~~

A configuração atual compila o alvo `azahar_libretro` com renderer de software. Ela é útil para validar a API e os callbacks sem compartilhar um contexto OpenGL/Vulkan com o presenter wgpu do Aceris. Não prova desempenho de jogo nem paridade visual.

Teste da ponte:

~~~sh
cargo run -p aceris-desktop --bin aceris-azahar-probe -- \
  build/azahar-rf-libretro-host/bin/Release/azahar_libretro.so \
  /caminho/para/jogo.3ds \
  /caminho/para/dados-do-sistema \
  /caminho/para/saves \
  120
~~~

A extensão da biblioteca varia por plataforma. O build Android do núcleo C++ e seu empacotamento no APK ainda não estão ligados à aplicação. O workflow Rust do APK não prova que a biblioteca Azahar C++ está presente no pacote.

## Próximos marcos obrigatórios

1. Integrar uma única sessão Azahar `Core::System` ao ciclo normal da interface Aceris, aposentando a execução guest da implementação Rust nessa sessão.
2. Portar os recursos Aceris que faltarem para os módulos Azahar correspondentes e incorporar os testes existentes.
3. Ligar vídeo, áudio, touchscreen, controles e lifecycle sem readback síncrono desnecessário.
4. Construir e empacotar o runtime C++ em Windows/Linux/macOS e Android ARM64.
5. Validar com homebrew conhecido e jogos de teste obtidos legalmente, em hardware real.

Não declarar o núcleo unificado como concluído enquanto os itens acima e os critérios do documento de arquitetura não passarem.
