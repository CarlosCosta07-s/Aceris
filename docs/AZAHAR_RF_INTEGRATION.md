# Integração do núcleo Azahar-RF

**Estado:** primeira camada de coexistência C++/Rust adicionada em 20/12/2026. Ainda não é o motor padrão e não substitui o núcleo Aceris.

## Fonte incorporada

O repositório completo [rfandango/azahar-rf](https://github.com/rfandango/azahar-rf) está incluído em vendor/azahar-rf como submódulo Git, fixado na revisão:

`c6b535df8e9e157a91fa0f82ff7ab5872749cd73`

O submódulo preserva a linguagem C++, o histórico, o arquivo GPL e os avisos originais. Não é uma cópia manual de diretórios. Para obter os fontes e as dependências aninhadas:

~~~sh
git submodule update --init --recursive
~~~

O fork declara-se experimental e direcionado a Android com GPU Qualcomm Adreno. A revisão contém o núcleo completo herdado do Azahar, mas as alterações próprias do RF estão concentradas principalmente em Android, drivers Adreno, vídeo e ajustes específicos. Isso não demonstra suporte em PC nem em GPUs não-Adreno.

## Fronteira de integração

O Aceris continua sendo o host. O crate aceris-azahar-bridge carrega a biblioteca C++ azahar_libretro no mesmo processo e usa somente a API C Libretro para transferir caminhos de arquivos do usuário, carregamento e execução por frame, botões/analógicos/mouse/ponteiro, quadros XRGB8888, áudio estéreo PCM e mensagens.

A API Libretro do Azahar mantém um Core::System singleton. Por isso a ponte permite uma única instância Azahar ativa por processo. O núcleo Rust atual permanece disponível como motor separado; não há compartilhamento direto de estruturas internas, CPU state, RAM guest ou objetos de GPU entre as implementações.

## Build inicial: renderer de software

A primeira configuração desliga OpenGL e Vulkan e força o renderer de software. Essa escolha é intencional: a API atual do presenter wgpu do Aceris não compartilha um contexto Vulkan/OpenGL com o renderer C++ do Azahar. O modo de software permite validar carregamento, execução, vídeo e áudio através de callbacks comuns, mas pode ter desempenho baixo e não é a configuração final de desempenho.

~~~sh
git submodule update --init --recursive
tools/build-azahar-rf-libretro.sh
~~~

O artefato resultante é uma biblioteca compartilhada chamada azahar_libretro dentro da pasta bin do build. A extensão varia por plataforma.

## Teste de ligação no desktop

Depois de compilar a biblioteca, o executável de sondagem carrega o núcleo no processo Aceris:

~~~sh
cargo run -p aceris-desktop --bin aceris-azahar-probe -- \
  build/azahar-rf-libretro-host/bin/Release/azahar_libretro.so \
  /caminho/para/jogo.3ds \
  /caminho/para/dados-do-sistema \
  /caminho/para/saves \
  120
~~~

A sondagem informa geometria, taxa de quadros, quadros recebidos e amostras de áudio. Use somente imagens de jogos e dados de sistema que você tenha direito de utilizar; o repositório não incorpora firmware, chaves ou jogos.

## O que ainda não está concluído

1. Ligar a seleção Aceris/Azahar-RF à sessão de jogo da interface desktop e Android.
2. Empacotar e carregar automaticamente a biblioteca nativa no APK.
3. Apresentar os quadros recebidos no canvas atual e encaminhar áudio ao mixer do frontend.
4. Ligar controles físicos, toque e tela inferior ao mapeamento de entrada do backend.
5. Validar build C++ e ponte em CI para Windows, Linux, macOS e Android ARM64.
6. Implementar um backend de renderização acelerada compartilhável, sem readback síncrono por frame.

**Não declarar compatibilidade de jogos nem conclusão de emulação com base apenas na existência do submódulo ou na compilação da ponte.** A validação depende de builds e testes em hardware real.
