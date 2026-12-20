# Validação do núcleo nativo Azahar-RF

O fonte integral fica em `vendor/azahar-rf`, fixado na revisão registrada em `docs/AZAHAR_PROVENANCE.md`. Os builds nativos são validados pelo workflow `Build Azahar-RF native core`, separado do CI Rust.

O workflow faz checkout recursivo do repositório e dos submódulos upstream, aplica os patches de compatibilidade documentados em `docs/AZAHAR_PATCHES.md`, compila o alvo `azahar_libretro` com renderer de software para Linux x86_64 e Android `arm64-v8a`, verifica o binário ELF e publica os dois artefatos por 14 dias.

Execução local:

~~~sh
git submodule update --init --recursive
tools/build-azahar-rf-libretro.sh --host
ANDROID_NDK=/caminho/para/ndk tools/build-azahar-rf-libretro.sh --android
~~~

Esta é uma etapa de construção do núcleo nativo, não ainda a troca da sessão de jogo no frontend. Os artefatos não devem ser usados como evidência de integração de vídeo/áudio/controles no aplicativo até a ponte ser ligada ao ciclo normal de sessão e testada em hardware.
