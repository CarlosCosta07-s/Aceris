# Teste do Aceris em aparelho Android

> Guia de teste inicial. Estado do repositório consultado em 27/11/2026. O APK é de desenvolvimento, arm64-v8a, assinado com chave descartável gerada no CI. A compilação/assinatura não equivale a um teste em dispositivo físico.

## APK de teste

O workflow `.github/workflows/android-apk.yml` compila o frontend nativo Rust e empacota um APK debug ARM64. Ele roda em pushes à branch `main` e também pode ser iniciado manualmente.

Quando a execução terminar com sucesso:

1. Abra GitHub → Aceris → Actions.
2. Entre no workflow **Build Android APK** mais recente com resultado verde.
3. Baixe o artefato `aceris-android-arm64-debug`.
4. Extraia o ZIP e instale `aceris-debug.apk`.

O pacote utiliza o application ID provisório `org.aceris.emulator`, definido no manifesto atual. A assinatura é regenerada em cada execução do CI; para instalar uma nova compilação sobre a anterior será necessário desinstalar a versão antiga primeiro. Isso também remove os dados locais do app. Não use esta chave descartável para distribuição pública.

## Primeira abertura

1. Instale e abra Aceris.
2. Confirme que a introdução aparece e que o app chega à biblioteca.
3. Confirme que não fecha sozinho, que a tela se adapta à orientação/tamanho e que os toques são reconhecidos.
4. Abra e feche o app; teste pausa e retomada pelo alternador de aplicativos.
5. Saia de um jogo de teste pelo botão Voltar e registre a mensagem de diagnóstico HLE exibida na biblioteca.

## Onde colocar um arquivo de teste

O frontend Android atual procura os jogos na pasta `games` dentro do diretório de arquivos externos específico do app. Com o application ID atual, o caminho esperado é:

```
/storage/emulated/0/Android/data/org.aceris.emulator/files/games/
```

Crie a pasta `games` e coloque diretamente nela um arquivo que você tenha direito de usar, com extensão `.3ds`, `.cci`, `.cia` ou `.3dsx`. A NativeActivity usa a biblioteca compartilhada do Aceris, cujo scanner já lista os quatro formatos; a extensão é apenas um filtro de nome e não valida o conteúdo. O carregador agora aceita material criptográfico local opcional para NCSD/CCI e CIA. Para configurá-lo, crie `games/.aceris/sysdata/` e coloque ali o seu `aes_keys.txt` e, quando necessário, `seeddb.bin` obtidos legalmente do seu próprio dispositivo. O Aceris lê apenas os campos KeyX por slot, `common0`–`common5` e a SEEDDB; não gera nem distribui esses arquivos, e não os inclui no pacote.

Com o diretório de chaves ausente, NoCrypto NCSD/CIA e 3DSX continuam funcionando. Com dados de chave válidos, o loader pode tentar descriptografar NCSD/CIA, mas ainda não existe compatibilidade comercial confirmada: o teste deve registrar o resultado real e as falhas. Instalação persistente de CIA, updates/DLC e ROM Bundles não estão implementados. Nunca copie chaves, seeds, tickets, firmware ou jogos para o GitHub/CI.

O frontend Android ainda não oferece um seletor SAF para os arquivos de configuração. Se o gerenciador de arquivos do Android bloquear o acesso a `Android/data`, conecte o telefone a um computador com ADB e use:

```sh
adb shell mkdir -p /sdcard/Android/data/org.aceris.emulator/files/games/.aceris/sysdata
adb push "SEU_ARQUIVO.3ds" /sdcard/Android/data/org.aceris.emulator/files/games/
adb push "aes_keys.txt" /sdcard/Android/data/org.aceris.emulator/files/games/.aceris/sysdata/
adb push "seeddb.bin" /sdcard/Android/data/org.aceris.emulator/files/games/.aceris/sysdata/
```

Substitua `SEU_ARQUIVO.3ds` pelo caminho do seu arquivo local. Você também pode copiar `.cci`, `.cia` ou `.3dsx`; todos aparecem na biblioteca. Para um primeiro teste de execução sem configurar chaves, prefira um NCSD `.3ds`/`.cci` sem criptografia ou um CIA de conteúdo claro com NCCH NoCrypto. Um CIA ou NCSD criptografado poderá ser listado, mas será recusado pelo lançamento normal. O Aceris segue uma política de conteúdo descriptografado e não possui configuração de chaves de usuário. Não renomeie a extensão para contornar validação. Não envie o arquivo de jogo nem chaves ao GitHub ou ao workflow.

## Coleta de diagnóstico

Com ADB habilitado:

```sh
adb logcat -c
adb logcat
```

Inicie Aceris, reproduza o problema e capture as linhas do momento da falha. Registre também:

- modelo do telefone e SoC;
- versão Android;
- GPU e versão do driver, se disponíveis;
- RAM total e espaço livre;
- se a janela abriu, se a biblioteca apareceu e se o arquivo foi listado;
- se o backend Vulkan/OpenGL ES iniciou ou se houve fallback para CPU;
- tempo por quadro/FPS observado, aquecimento, travamentos e mensagem de erro.

## Limites conhecidos

- A CI compila a biblioteca ARM64; não prova que o app instala/abre no seu aparelho.
- O presenter Vulkan/OpenGL ES atual recebe os frames LCD já compostos pelo núcleo; ele não substitui o rasterizador PICA200 em CPU.
- Um perfil de desktop anterior registrou aproximadamente 3,5 FPS com o workload Cookie Clicker. O desempenho Android ainda é desconhecido e precisa ser medido.
- Áudio real, compatibilidade de jogos e funcionamento de todos os gestos/teclas continuam sem confirmação em aparelho.
- O APK gerado é um build experimental de desenvolvimento, não um lançamento.

## Critérios de aceite do primeiro teste físico

- APK instala e abre sem crash.
- Introdução e biblioteca aparecem.
- Retorno/pausa/retomada não deixam uma superfície ou thread nativa pendurada.
- Biblioteca detecta um arquivo compatível presente na pasta `games`.
- O primeiro diagnóstico do loader/HLE fica legível quando a execução falha.
- São guardados logs e dados do aparelho para reproduzir o resultado.

## Medição de FPS e frametime no Android (opt-in)

O render thread pode emitir um resumo de desempenho a cada cinco segundos. A coleta fica desativada por padrão. Para habilitá-la, crie o arquivo de configuração abaixo com o conteúdo `1`:

```sh
adb shell mkdir -p /sdcard/Android/data/org.aceris.emulator/files/games/.aceris
adb shell "echo 1 > /sdcard/Android/data/org.aceris.emulator/files/games/.aceris/android_performance_log_v1.txt"
```

Reinicie o Aceris e filtre o Logcat:

```sh
adb logcat -c
adb logcat | grep "Aceris Android performance"
```

No PowerShell, substitua `grep` por `findstr`.

Para desativar, remova o arquivo e reinicie o Aceris:

```sh
adb shell rm /sdcard/Android/data/org.aceris.emulator/files/games/.aceris/android_performance_log_v1.txt
```

Cada relatório cobre cinco segundos e usa até 300 amostras recentes. Os campos são:

- `presented_fps`: apresentações concluídas por segundo, não FPS guest nem velocidade de emulação.
- `render_ms_avg/p50/p95`: duração da função de renderização no host, incluindo bloqueio da janela, `App::step_into` e apresentação.
- `app_step_ms_p95`: tempo de `App::step_into`; inclui execução do jogo e composição do frame, não é tempo isolado da CPU guest.
- `present_ms_p95`: tempo gasto pelo presenter Vulkan/OpenGL ES ou pelo fallback `ANativeWindow`.
- `present_interval_ms_p50/p95`: intervalo entre apresentações concluídas; lacunas acima de dois segundos são descartadas para não confundir pausa/retomada com o ritmo normal.
- `gpu_present`: porcentagem das apresentações concluídas pelo presenter `wgpu`; o restante foi apresentado pelo fallback CPU.
- `frames_not_presented`: tentativas de renderização sem apresentação concluída.

A primeira janela pode incluir a inicialização fria do presenter e do driver. Compare relatórios subsequentes e anote aparelho, SoC, GPU/driver, perfil e duração do ensaio. Essa telemetria mede o caminho host; ela não altera clock, timers, orçamento de instruções, resolução guest ou temporização do 3DS.

## Caminho de cópia CPU contíguo (27/11/2026)

O fallback `ANativeWindow` agora detecta buffers com stride exatamente igual à largura do frame e dimensões idênticas. Nesse caso, copia o frame RGBA inteiro em uma operação; em buffers com padding ou dimensões recortadas, mantém a cópia por linha.

Esse caminho só atua quando o presenter GPU não está sendo usado. Para testá-lo, registre o backend selecionado no log e faça um ensaio com presenter GPU e outro com fallback CPU, mantendo o mesmo aparelho, jogo, resolução e sequência de entrada. Não considere o build ARM64 como evidência de aceleração: a cópia ainda precisa ser medida em hardware físico.


## Diagnóstico da seleção de jogos (Android)

O Aceris agora registra, no Logcat com a tag `Aceris`, os estágios da abertura sem imprimir o caminho privado do arquivo:

- `GAME_LOAD_BEGIN`: extensão e tamanho do contêiner;
- `GAME_LOAD_SYSTEM_BEGIN/READY`: construção do sistema;
- `GAME_LOAD_EXECUTABLE_BEGIN/READY/FAILED`: preparação do executável e duração;
- `GAME_LOAD_SESSION_ACTIVE`: sessão entregue ao emulador;
- `GAME_BOOT_FIRST_GUEST_FRAME_BEGIN/READY/FAILED`: primeira execução ARM11 e duração.

Para coletar um teste:

```sh
adb logcat -c
adb logcat -s Aceris:I Aceris:E AndroidRuntime:E DEBUG:F
```

Inicie o Aceris, selecione uma única cópia do jogo e, quando o app fechar ou congelar, preserve o Logcat imediatamente. Não envie o arquivo do jogo. O último marcador permite separar falha na construção do sistema, no carregamento NCCH/ExeFS e na primeira execução guest.

O Android não calcula o SHA-256 completo do CIA/CCI no caminho de abertura. Essa impressão digital é metadado destinado a futuros save states; como snapshots completos ainda não estão disponíveis, ler vários gigabytes durante a seleção só atrasaria a inicialização.
