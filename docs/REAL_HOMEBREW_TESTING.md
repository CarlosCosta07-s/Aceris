# Testes com homebrew real

Este guia registra a validação do arquivo Super Mario 64 – 3DS Port (Luigi
Version) fornecido pelo mantenedor e explica como repetir o teste de boot
localmente. O CIA não é copiado para o repositório, CI ou releases.

## Super Mario 64 – 3DS Port (Luigi Version)

O arquivo local foi inspecionado estruturalmente. Os valores observados são:

| Campo | Valor |
|---|---:|
| Title ID (ticket e TMD) | `0x000400000FAA5C00` |
| Índice de conteúdo de boot | `0` |
| Índice de chave comum do ticket | `0` |
| Início do conteúdo | `0x3900` |
| Tamanho do conteúdo | `0x770C00` |
| Tipo do conteúdo no TMD | `0x0000` (sem AES-CBC externo) |
| NCCH program ID | `0x000400000FAA5C00` |
| NCCH flags | `00 00 00 00 01 02 00 07` |
| NCCH NoCrypto | ativado |

As verificações SHA-256 também foram repetidas diretamente sobre o arquivo:
o conteúdo confere com o digest do TMD; o hash da tabela de informações e o
grupo de registros do TMD conferem; o hash do extended header NCCH confere; o
hash da superblock ExeFS confere; e os digests dos quatro arquivos ExeFS
(`.code`, `banner`, `icon` e `logo`) conferem.

**Correção importante:** a flag NoCrypto está ativa no NCCH. Este homebrew não
precisa de chaves de console para ser carregado pelo caminho CIA sem
criptografia do Aceris. A conclusão anterior de que o NCCH deste arquivo
exigia chaves estava incorreta.

O extended header marca o ExeFS/.code como comprimido (flag bit 0). O teste
manual abaixo força a preparação ARM11, que inclui validação do extended
header, ExeFS, digest do `.code` e caminho de descompressão BLZ.

## Repetir o teste com o arquivo original

O teste de integração é intencionalmente ignorado por padrão: ele depende do
arquivo local e não deve transferi-lo ao CI.

Linux/macOS:

```sh
export ACERIS_REAL_CIA="/caminho/local/para/Super Mario 64 Luigi.cia"
cargo test -p aceris-core --test cia_real_homebrew -- --ignored --nocapture
```

PowerShell:

```powershell
$env:ACERIS_REAL_CIA = "C:\caminho\para\Super Mario 64 Luigi.cia"
cargo test -p aceris-core --test cia_real_homebrew -- --ignored --nocapture
```

O teste executa as seguintes etapas:

1. Abre o CIA e valida ticket, TMD, bitmap e faixa do conteúdo.
2. Confere o hash SHA-256 de todo o conteúdo e valida o cabeçalho NCCH.
3. Confirma Title ID e flag NoCrypto.
4. Prepara o espaço ARM11 e exige validação do extended header, da superblock
   ExeFS, do digest do `.code` e da preparação BLZ.
5. Carrega o arquivo pelo mesmo `System::load_executable_file` usado pelo
   launcher, sem fornecer chaves.
6. Executa um frame com limite de 50.000 instruções e registra instruções
   executadas, motivo de parada da CPU, listas GSP e atualizações LCD.

O teste é compilado pelo CI, mas permanece ignorado durante a execução
automática porque o arquivo do mantenedor não faz parte do repositório nem dos
runners.

## Limites do resultado

- A validação estrutural do ticket/TMD e seus hashes não equivale à verificação
  RSA/ECDSA das assinaturas; o parser atual não valida a cadeia de certificados.
- O teste manual ainda precisa ser executado no ambiente que possui o arquivo
  CIA. A inspeção binária isolada não prova que o Aceris conseguiu executar o
  guest.
- Passar o teste de um frame confirma que a sessão ARM11 iniciou e avançou;
  não prova compatibilidade completa, áudio, controles, rendering PICA200
  correto ou gameplay contínuo.
- O arquivo original permanece fora do repositório, CI, issues e releases.


## Atualização: Lua Player Plus Cookie Clicker (CIA) — 22/11/2026

Um homebrew real fornecido localmente pelo mantenedor foi usado para avançar além da preparação NCSD. O CIA tem conteúdo NCCH NoCrypto e Title ID `0004000000F23F00`; o arquivo não foi adicionado ao repositório nem à CI.

### Resultado observado

- O Aceris carregou o CIA, preparou o código ARM11 e executou o runtime Lua Player Plus.
- O aplicativo leu seu RomFS, publicou framebuffers e desenhou sua própria tela de erro.
- A falha observada foi `cannot initialize Sound module`.
- Após HLE mínimo de `csnd:SND`, `csndInit` passou, mas `Sound.init` continuou falhando em rotina interna do LPP. Nenhuma requisição DSP apareceu no trace observado; a causa precisa ser rastreada.
- Ensaio headless de 300 quadros, orçamento de 4.000.000 instruções por quadro, levou aproximadamente 100 segundos de CPU host. Não é jogável em tempo real.

Esse avanço chega a uma tela produzida pelo próprio aplicativo, mas não é boot funcional nem gameplay. O teste anterior de Super Mario 64 – 3DS Port não deve ser descrito como execução real concluída sem evidência adicional.

> **Estado verificado em 22/11/2026 — HEAD 0dc68f9a2f0b17253cc491a1d3dd363fdffa1a3c.** CI aprovada em Linux, Windows, macOS e Android arm64-v8a. O homebrew Lua Player Plus Cookie Clicker em CIA NoCrypto carregou, executou código ARM11, leu RomFS e desenhou sua própria tela de erro. csndInit passou após HLE inicial de csnd:SND, mas Sound.init ainda falha. Nenhum jogo jogável foi validado.


## Atualização: primeiro quadro gráfico do Cookie Clicker (24–25/11/2026)

- Com a renderização PICA200 guest habilitada nos frontends e as correções de stride/formato/layout de atributos, o homebrew Lua Player Plus Cookie Clicker deixou de produzir apenas uma tela preta.
- No ensaio manual registrado em 24/11, após 450 quadros com orçamento de 4.000.000 instruções por quadro, a tela superior exibiu a abertura do port (texto "PORT BY" e "CRECKERYOP" na orientação esperada). Cada lista observada escreveu 192.000 pixels.
- A tela inferior continuou preta. O resultado não demonstra gameplay, entrada funcional ou áudio; a falha de inicialização `Sound.init` ainda precisa ser rastreada.
- Em 25/11, a unidade PICA200 procedural foi conectada ao TEV e ganhou um modelo de ruído de referência em software. Isso ainda não foi validado em console físico nem confirmado como a causa de qualquer resultado visual do Cookie Clicker.
- A CI mais recente do HEAD `3b85bf258d8d197ad1dafc79333f8fdbcf7c8574` passou em Linux, Windows, macOS e Android ARM64 no workflow [45603812470](https://github.com/CarlosCosta07-s/Aceris/actions/runs/45603812470). Nos desktops, formatação, build, Clippy, testes completos e benchmark release passaram; no Android, o app e o benchmark ARM64 release foram compilados. A CI não contém o CIA e não executa este teste manual ignorado.

### Repetir a validação com o CIA Cookie Clicker fornecido

O teste `validates_and_runs_real_cookie_clicker_cia_without_console_keys` foi adicionado como teste ignorado. Ele valida Title ID, ticket, seleção do conteúdo de boot, ausência de criptografia externa, flag NoCrypto do NCCH, preparação ARM11, carregamento pelo caminho padrão e execução de um quadro. O arquivo permanece no computador do mantenedor.

Linux/macOS:

```sh
export ACERIS_COOKIE_CLICKER_CIA="/caminho/local/para/0004000000F23F00 Cookie Clicker.cia"
cargo test -p aceris-core --test cia_real_homebrew validates_and_runs_real_cookie_clicker_cia_without_console_keys -- --ignored --nocapture
unset ACERIS_COOKIE_CLICKER_CIA
```

PowerShell:

```powershell
$env:ACERIS_COOKIE_CLICKER_CIA = "C:\caminho\para\0004000000F23F00 Cookie Clicker.cia"
cargo test -p aceris-core --test cia_real_homebrew validates_and_runs_real_cookie_clicker_cia_without_console_keys -- --ignored --nocapture
Remove-Item Env:ACERIS_COOKIE_CLICKER_CIA
```

O arquivo anexado nesta sessão foi mantido fora do repositório. Seu SHA-256 local é `d047701f8e9b4127436046f5a650dede06e03bc1b5f1b271981d4ea27db58093`. **Esse fingerprint identifica o arquivo, mas não significa que o teste acima tenha sido executado nesta sessão.**


### DSP service-access investigation — 25/11/2026

- A structural inspection of the supplied CIA confirmed Title ID `0004000000F23F00`, matching ticket/TMD IDs, boot content index 0, a valid TMD content SHA-256, NCCH NoCrypto, and an ACI service list containing `dsp::DSP`.
- Static inspection of the decompressed guest `.code` places `Sound.init` at VMA `0x0010F7B0`; its path calls the LPP initialization routine at `0x001E8848`, which reaches the DSP setup routine at `0x001EBD88`. The DSP setup first obtains `dsp::DSP` through the service-manager wrapper and only then sends its DSP IPC command.
- The ACI therefore does not justify bypassing service permissions. The missing DSP command may be downstream of a failed `srv:GetServiceHandle` or an uninitialized `srv:` client handle. Static disassembly alone cannot distinguish those runtime outcomes.
- The ignored CIA test now asserts that the parsed NCCH ACI grants `dsp::DSP`. The HLE service manager also records failed `GetServiceHandle` attempts in `System::unhandled_requests()`, including missing RegisterClient, malformed request, ACL denial, unknown service and HLE-handle allocation failure. This makes the next real run diagnostic instead of silently returning an IPC error.
- The file and decompressed `.code` remain local analysis artifacts; neither was added to the repository, CI or releases.


- O frontend Android agora preserva o primeiro diagnóstico `srv:GetServiceHandle` (ou a primeira solicitação HLE não atendida) no status da biblioteca quando o usuário sai do jogo. Se o guest parar por erro, a mensagem de interrupção também inclui esse diagnóstico. Assim o ensaio do Cookie Clicker pode ser inspecionado no próprio aparelho após voltar à biblioteca.


### Static analysis update — external DSP firmware file (08/12/2026)

The maintainer-supplied Cookie Clicker CIA was inspected locally and was not
added to Git. Its boot NCCH is NoCrypto, its TMD content digest matches the
content bytes, and its ACI grants `cfg:u`, `dsp::DSP`, and `fs:USER`.
The executable's `.code` image was decompressed locally and disassembled for
this investigation.

The LPP audio initialization routine at VMA `0x001E8848` does more than
request the DSP service. Before reaching the DSP setup at `0x001EBD88`, it
opens an external file through `fs:USER OpenFileDirectly` (IPC header
`0x08030204`): archive ID `9` (SDMC), path `/3ds/dspfirm.cdc`. It then queries
the returned file handle with `GetSize` (header `0x08040000`). The DSP setup
later obtains `dsp::DSP` and sends its first DSP IPC request.

The CIA itself does not contain `/3ds/dspfirm.cdc`: the NCCH ExeFS contains
`.code`, `banner`, `icon` and `logo`; its RomFS contains the application's
own files under the root and `data`, with no `3ds/dspfirm.cdc`. This file is
therefore an external SDMC dependency, not something the emulator can read
from this CIA's RomFS.

Aceris maps SDMC under the configured storage root:
- Desktop: `<game>.aceris-data/sdmc/3ds/dspfirm.cdc`.
- Android: `<games>/saves/<game file name>/sdmc/3ds/dspfirm.cdc`.

The guest's CFG lookup tries `cfg:i`, `cfg:s`, then `cfg:u`. This CIA's ACI
allows `cfg:u` (not `cfg:i` or `cfg:s`), and Aceris has the corresponding
`cfg:u` endpoint and `GetConfigInfoBlk2` command. The supported sound-mode
block is `0x00070001`. Do not weaken the service ACL to make the other names
succeed: the guest has a permitted fallback. The ACI also explicitly permits
`dsp::DSP`.

**Interpretation:** the missing external SDMC file is a concrete, static
candidate for the failure before any `dsp::DSP` IPC appears in the earlier
trace. It is not yet a runtime-confirmed diagnosis: Aceris could not be built
or run in this analysis environment, and the configured external SDMC folder
was not inspected. The absence of the file from the CIA is confirmed; the
presence or absence of a separately supplied copy in the user's SDMC is not.

Aceris now records failed `fs:USER OpenFile`/`OpenFileDirectly` attempts with
the archive, guest path, host error and 3DS result in
`System::unhandled_requests()`; `ACERIS_TRACE_SVC=1` also prints the decoded
path and open result. This should make the next local run distinguish a
missing `dspfirm.cdc` from a service-manager or DSP IPC failure.

Even with that file present, this does not prove audible output: the current
DSP HLE validates DSP1 component data but does not execute the DSP firmware.
No firmware, ROM, key or CIA was added to the repository or CI.


## Capturar o diagnóstico de `Sound.init` e DSP

O trace IPC agora mostra o tipo do serviço, o handle, a requisição e a resposta.
Use o arquivo Cookie Clicker fornecido localmente pelo mantenedor; não copie o
CIA para o repositório nem para CI. A execução abaixo preserva o início da
execução, onde o jogo solicita os serviços. O limite de 450 quadros corresponde
à janela usada na validação visual anterior, não é uma afirmação de que o áudio
vá inicializar até esse quadro.

A rotina de inicialização interna do LPP identificada por disassembly fica em
`0x001E8848`; o caminho que prepara o DSP fica em `0x001EBD88`. Use também
`ACERIS_WATCH_PC` para registrar cada instrução desse intervalo. O watch mostra
`PC`, `CPSR` e todos os registradores `r0-r15`, incluindo `SP` e `LR`.
Ativá-lo força o despacho preciso, desabilitando o caminho rápido da CPU; a
execução ficará mais lenta e seus tempos não devem ser usados como benchmark.

PowerShell:

```powershell
$env:ACERIS_TRACE_SVC = "1"
$env:ACERIS_WATCH_PC = "001E8848-001EBD88"
cargo run --release -p aceris-core --example benchmark -- "C:\CAMINHO\Cookie Clicker.cia" --warmup 0 --frames 450 --instruction-budget 4000000 2> .\aceris-cookie-clicker-ipc.txt
Remove-Item Env:ACERIS_TRACE_SVC
Remove-Item Env:ACERIS_WATCH_PC
```

Linux/macOS:

```sh
ACERIS_TRACE_SVC=1 ACERIS_WATCH_PC=001E8848-001EBD88 cargo run --release -p aceris-core --example benchmark -- "/caminho/Cookie Clicker.cia" --warmup 0 --frames 450 --instruction-budget 4000000 2> ./aceris-cookie-clicker-ipc.txt
```

Procure primeiro por `srv:GetServiceHandle` e `service=Dsp` no trace. Para cada
IPC DSP, compare o cabeçalho/argumentos da requisição com as palavras da resposta;
em especial, verifique se `RecvData` retorna o valor esperado para o registrador
consultado e se `RecvDataIsReady` é chamado. A lista HLE impressa no resumo ajuda
a identificar comandos desconhecidos, mas não substitui a sequência IPC.

O trace pode ser grande. Mantenha o CIA e o arquivo completo localmente; para
revisão, compartilhe somente as linhas relevantes de `srv:` e `service=Dsp`,
incluindo as respostas imediatamente anteriores ao erro `Sound.init`.


## Montagem separada do SDMC para o firmware DSP (08/12/2026)

O core agora permite montar o archive SDMC em uma pasta host independente da
raiz que contém saves e extdata. No Android, quando o acesso ao armazenamento
compartilhado foi concedido, a raiz montada é
`<armazenamento compartilhado>/Aceris/sdmc`; o arquivo investigado pelo
Cookie Clicker deve estar em `Aceris/sdmc/3ds/dspfirm.cdc`. Sem essa permissão,
o frontend mantém o SDMC privado por jogo em
`<games>/saves/<nome do jogo>/sdmc`. No desktop, o caminho por jogo continua
sendo `<game>.aceris-data/sdmc`.

A regressão `fs_user_opens_and_reads_dsp_firmware_from_sdmc` cobre o fluxo
guest-facing `fs:USER OpenFileDirectly` no archive 9, abertura do caminho
UTF-8 `/3ds/dspfirm.cdc`, consulta `GetSize` e leitura do conteúdo pela sessão
de arquivo. O teste usa bytes sintéticos: não contém firmware real, não carrega
o componente DSP1, não valida a inicialização do Cookie Clicker e não prova
áudio audível. A CI deste commit precisa concluir antes de marcar a regressão
como aprovada.
