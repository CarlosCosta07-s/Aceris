# Teste imediato do Aceris

**Atualizado:** 11/12/2026  
**Branch:** `main`  
**Commit do APK:** `5523e0ec06c684a00f1524dae158be07df9af287`

Este documento substitui novas rodadas genéricas de auditoria: o próximo marco é testar o build atual num aparelho real e corrigir os bloqueios observados, não ampliar a interface.

## 1. APK Android disponível

O workflow **Build Android APK** terminou com sucesso:

- Execução: https://github.com/CarlosCosta07-s/Aceris/actions/runs/48910627657
- Artefato: `aceris-android-arm64-debug`
- Arquitetura: Android ARM64 / `arm64-v8a`
- SHA-256 do ZIP do artefato: `f5ffb67d3db7b0b655bfc386df949c0f01afecd6908cbd40f18a8e8960a204b3`
- Expiração informada pelo GitHub: 26/12/2026.

Baixe o artefato na seção Artifacts dessa execução, extraia o ZIP e instale `aceris-debug.apk`. A assinatura é de desenvolvimento; para substituir uma instalação assinada por outra chave, desinstale a versão anterior primeiro (isso apaga os dados locais do aplicativo).

## 2. Primeiro teste no aparelho

O identificador atual é `org.aceris.emulator`. O diretório de jogos app-specific é:

```text
/storage/emulated/0/Android/data/org.aceris.emulator/files/games/
```

Coloque nesse diretório um homebrew CIA/3DSX que você tenha direito de usar. Para repetir o teste de progresso já alcançado no desenvolvimento, use o Cookie Clicker NoCrypto fornecido localmente pelo mantenedor. O CIA não deve ser enviado ao GitHub, à CI ou a esta documentação.

Com ADB, a coleta mínima é:

```sh
adb logcat -c
adb logcat -s Aceris:I Aceris:E AndroidRuntime:E
```

Abra o Aceris, selecione o título e registre:

1. O aplicativo abre e chega à biblioteca?
2. O título aparece na biblioteca e é carregado?
3. As duas telas aparecem e atualizam?
4. Toque e botões alteram o jogo?
5. O jogo permanece executando após pausa/retomada?
6. Há áudio audível? Se não, registre a primeira mensagem/erro de áudio.
7. Registre o modelo do aparelho, SoC, GPU/driver, versão Android e FPS/frametime observado.

Não use o FPS de apresentação do host como se fosse velocidade guest. Para métricas, siga `docs/ANDROID_DEVICE_TRIAL.md`.

## 3. Diagnóstico específico do áudio Cookie Clicker

A investigação estática do executável identificou que a rotina `Sound.init` tenta abrir `/3ds/dspfirm.cdc` pelo archive SDMC antes de solicitar `dsp::DSP`. O arquivo não está dentro do CIA analisado. A ausência na SDMC do aparelho ainda precisa ser confirmada por execução; portanto, isso é uma hipótese forte, não uma causa runtime já provada.

Quando o Android concede acesso ao armazenamento compartilhado, a localização esperada pelo Aceris é:

```text
<armazenamento compartilhado>/Aceris/sdmc/3ds/dspfirm.cdc
```

Sem essa permissão, o fallback é privado por jogo:

```text
<games>/saves/<nome do jogo>/sdmc/3ds/dspfirm.cdc
```

Use somente um arquivo obtido legalmente do próprio dispositivo. O Aceris não deve distribuir firmware, chaves ou jogos. Não relaxar a ACL de serviços para contornar falhas de inicialização: o CIA analisado autoriza `cfg:u`, `dsp::DSP` e `fs:USER`, e a ordem de fallback de CFG deve ser preservada.

## 4. Transposições Azahar — escopo fechado

A licença raiz atual do Azahar é GPLv3+, e o Aceris declara GPL-3.0-or-later. A licença de cada arquivo de origem continua sendo verificada individualmente. Toda transposição precisa fixar SHA upstream, preservar avisos aplicáveis, ser marcada no arquivo Rust e registrada em `docs/AZAHAR_PROVENANCE.md`.

As atualizações recentes de DSP a avaliar/portar, em ordem:

1. **Mixer em ponto fixo e soft clipping** — Azahar `4d6b45fe2417ea96309802938b732607e2798296`. Portar as operações Q15, saturação/wrap e o pipeline dos mixers; manter testes diferenciais para mono/stereo e AUX.
2. **Surround** — Azahar `9da999015940673ff7f7148f5181c907c863589c`. Portar estrutura/configuração e filtros somente após o caminho estéreo estar estável.
3. **Interpolação polifásica e precisão de amostras** — Azahar `1235cd4ed8be1f6bb6cc73292ecbe2c0c0c7f6a8`. Portar tabela/algoritmo e estado de interpolação, preservando o fallback linear.
4. **Sleep/wakeup fiel** — Azahar `cf943472ef70eb58a3c41876e0fe65f2d8ee80c8`. Portar o estado serializado de fontes/mixer somente com testes de round-trip e transições.

Esses itens são referências upstream, não funcionalidades já incorporadas no Aceris. Não copiar o subsistema C++ inteiro nem remover componentes Aceris funcionais sem equivalência testada.

## 5. Regra de encerramento do ciclo

Até o teste físico do build atual:

- congelar novas funcionalidades de interface;
- não começar JIT, save states completos ou reescrita ampla de GPU;
- corrigir somente falhas reproduzidas no teste e regressões da CI;
- depois do teste, portar um item DSP por vez, com CI verde antes do próximo.

**Critério mínimo para sair deste ciclo:** APK instala e abre em aparelho real, carrega o homebrew de teste, apresenta as duas telas, aceita toque/controle e mantém execução após pausa/retomada. Áudio e desempenho devem ser relatados separadamente; não declarar compatibilidade geral de jogos comerciais com base nesse único título.
