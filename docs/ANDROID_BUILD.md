# Android: build, empacotamento e validação

> **Estado verificado em 22/11/2026 — HEAD 0dc68f9a2f0b17253cc491a1d3dd363fdffa1a3c.** CI aprovada em Linux, Windows, macOS e Android arm64-v8a. O homebrew Lua Player Plus Cookie Clicker em CIA NoCrypto carregou, executou código ARM11, leu RomFS e desenhou sua própria tela de erro. csndInit passou após HLE inicial de csnd:SND, mas Sound.init ainda falha. Nenhum jogo jogável foi validado.

## Estado atual

- O frontend Android é uma NativeActivity em Rust/FFI (`native_activity.rs`), com lógica em `app.rs`, UI em `ui.rs` e manifesto sem Java/Kotlin.
- O aplicativo Android é **somente horizontal (landscape)**. O `AndroidManifest.xml` fixa `android:screenOrientation="landscape"`; não existe modo retrato no Android. A renderização retrato do núcleo pode continuar existindo para outros frontends ou janelas, mas não é uma orientação permitida para o app Android.
- CI compila e linka `libaceris_android.so` para `arm64-v8a`; isso não comprova instalação, ciclo de vida, toque, áudio ou gameplay em aparelho físico.
- Existe saída AAudio (API 26+), mas nenhum áudio foi confirmado em dispositivo.
- O empacotamento APK abaixo é uma receita manual ainda não validada. O ID `org.aceris.emulator` é placeholder.

## Compilar a biblioteca

```sh
rustup target add aarch64-linux-android
cargo install cargo-ndk
cargo ndk -t arm64-v8a build -p aceris-android --release
```

Configure `ANDROID_NDK_HOME`.

## Empacotar APK (receita não validada)

Requer Android SDK Build Tools e `android.jar` compatível.

```sh
aapt2 compile --dir frontends/android/res -o build/res.zip
aapt2 link -o build/unsigned.apk -I "$ANDROID_JAR" --manifest frontends/android/AndroidManifest.xml build/res.zip
mkdir -p build/lib/arm64-v8a
cp target/aarch64-linux-android/release/libaceris_android.so build/lib/arm64-v8a/
(cd build && zip -r unsigned.apk lib)
zipalign -f -p 4 build/unsigned.apk build/aligned.apk
apksigner sign --ks <keystore> --out build/aceris.apk build/aligned.apk
adb install -r build/aceris.apk
```

Após instalar, validar ciclo de vida, recriação de superfície, pausa/retomada e confirmar que mudanças na posição física do aparelho não mudam o app para retrato. Validar também toque multitoque, teclas, gamepad, áudio e homebrew. Registrar aparelho, Android, ABI, comandos e logs.

## SDMC compartilhado

Quando a permissão de armazenamento compartilhado está concedida, o frontend
Android cria `<armazenamento compartilhado>/Aceris/sdmc/3ds` e monta
`<armazenamento compartilhado>/Aceris/sdmc` como raiz do archive SDMC do
Nintendo 3DS. Para o homebrew Cookie Clicker investigado, o arquivo
externo esperado fica em:

```text
<armazenamento compartilhado>/Aceris/sdmc/3ds/dspfirm.cdc
```

Os saves continuam isolados em `<games>/saves/<nome do jogo>`. Se a permissão
de armazenamento compartilhado não estiver concedida, o Aceris mantém o SDMC
padrão dentro da pasta de dados por jogo. O firmware não é distribuído pelo
Aceris: use somente arquivos extraídos legalmente pelo próprio usuário e nunca
adicione esse arquivo ao repositório, CI ou releases.

## Dados e limitações

Use apenas jogos obtidos legalmente pelo usuário. Nunca inclua CIA, 3DS, firmware, chaves ou saves no repositório/CI/issues/releases. Ainda não há teste documentado de APK em aparelho físico; eixos analógicos, remapeamento, HID, pause/resume e áudio real precisam de validação.
