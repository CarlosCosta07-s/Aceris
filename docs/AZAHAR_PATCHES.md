# Correções locais de compilação do Azahar-RF

A revisão upstream fica imutável e fixada em `vendor/azahar-rf`. O script
`tools/patch_azahar_rf.py` aplica correções pequenas no diretório de trabalho
do build. A aplicação é idempotente e falha explicitamente quando o código
upstream não corresponde ao contexto esperado; isso impede aplicar alterações
silenciosamente a uma revisão incompatível.

## Patches incluídos

| Arquivo upstream | Correção | Motivo |
|---|---|---|
| `src/common/error.cpp` | Em Android, selecionar a assinatura GNU de `strerror_r` também quando `HAVE_LIBRETRO` está definido. | O NDK usado no primeiro build retorna `char*`; o caminho XSI atribui a `int` e não compila. |
| `src/video_core/pica/program_analysis.cpp` | Converter explicitamente os quatro campos `BitField` de índice de registrador via `.Value()` e usar constantes `u32` nos ternários. | GCC rejeita as expressões ternárias que misturam `int` e `nihstro::BitField`. |
| `src/core/run_ahead_ram.h/.cpp` | Renomear o membro `PAGE_SIZE` para `RUN_AHEAD_PAGE_SIZE`. | O Bionic/NDK define `PAGE_SIZE` como macro e colide com o membro C++. |
| `src/core/core.cpp` | Condicionar a chamada `NativeExecutionWanted()` à macro `CITRA_NCE`. | Em builds sem NCE, os headers e a função não são declarados; a checagem é recurso opcional Android/ARM64. |

Os patches são apenas compatibilidade de compilação; não mudam algoritmos do
ARM11, kernel, IPC ou PICA. Os arquivos de origem permanecem cobertos pelos
cabeçalhos/licenças upstream (GPLv2-or-later para `error.cpp`, GPLv3-or-later
para `program_analysis.cpp`). A distribuição do código derivado continua
sujeita às licenças desses arquivos.

## Execução

O script de build chama o patcher automaticamente antes de configurar CMake:

~~~sh
tools/build-azahar-rf-libretro.sh --host
ANDROID_NDK=/caminho/para/ndk tools/build-azahar-rf-libretro.sh --android
~~~

Atualizar o submódulo exige reavaliar cada patch. Se o contexto já tiver sido
corrigido upstream ou mudado, o patcher interrompe e exige revisão manual.


A revisão do erro de Android também identificou a colisão do macro Bionic
`PAGE_SIZE` com o membro da classe de run-ahead. No Linux, a chamada da função
NCE estava fora da guarda de compilação usada pelos próprios includes. Ambos
são corrigidos no patcher com alterações restritas a identificadores e
compilação condicional; a lógica de memória especulativa e a seleção de CPU
permanecem intactas.


## Teste automático do patcher

`python3 tools/test_azahar_rf_patcher.py` cria uma árvore mínima com os
fragmentos upstream esperados, executa o patcher duas vezes e compara hashes
dos arquivos entre as execuções. O workflow nativo roda esse teste no Linux
antes da configuração CMake em ambos os alvos (host e Android).
