# Capas personalizadas da biblioteca

O Aceris pode usar capas fornecidas pelo usuário sem distribuir imagens de jogos no repositório ou no pacote do emulador.

## Onde colocar as capas

Para um jogo chamado `Pokemon Ultra Sun.3ds`, qualquer uma destas estruturas é válida:

```text
Jogos/
├── Pokemon Ultra Sun.3ds
└── Pokemon Ultra Sun.cover.bmp
```

ou:

```text
Jogos/
├── Pokemon Ultra Sun.3ds
└── covers/
    └── Pokemon Ultra Sun.bmp
```

O nome-base deve corresponder ao nome do arquivo do jogo, sem a extensão. A primeira capa válida encontrada é usada. Ao atualizar a biblioteca, o Aceris lê novamente as capas.

## Formato atualmente aceito

Nesta primeira implementação, as capas personalizadas precisam ser arquivos BMP:

- BMP sem compressão (BI_RGB), com cabeçalho DIB de 40 bytes ou maior;
- 24 ou 32 bits por pixel;
- até 2048 × 2048 pixels e 4.194.304 pixels no total;
- tamanho máximo de 32 MiB por arquivo.

PNG, JPEG, WebP, GIF e BMP comprimido ainda não são decodificados pelo carregador de capas. Converta a imagem para BMP de 24 bits ou BMP de 32 bits sem compressão antes de adicioná-la.

As imagens são limitadas e validadas antes de serem decodificadas. A leitura ocorre durante a inicialização ou atualização da biblioteca; a renderização dos quadros não faz leitura de arquivos.

## Prioridade e fallback

A ordem de apresentação é:

1. Capa BMP personalizada encontrada ao lado do jogo ou na pasta `covers`;
2. ícone SMDH interno, quando o formato e o arquivo contêm metadados legíveis;
3. arte geométrica original do Aceris, quando nenhuma imagem está disponível.

Quando existe título curto SMDH legível, ele substitui o nome do arquivo na biblioteca. Sem metadados, o nome-base do arquivo permanece.

Para arquivos `.cia`, o Aceris também tenta ler o SMDH do conteúdo de inicialização quando o conteúdo CIA está sem criptografia e o NCCH declara NoCrypto. O caminho verifica o hash do conteúdo no TMD, o hash do superbloco ExeFS e o hash do arquivo `icon`. Conteúdos CIA criptografados são ignorados por esse leitor de arte porque ele não recebe chaves; nesses casos, use uma capa BMP personalizada.

As capas personalizadas usam a área de arte do cartão e preservam a proporção da imagem. Os ícones SMDH continuam centralizados, sem serem ampliados como pôsteres.

## Privacidade e distribuição

O usuário escolhe e fornece as próprias imagens. Não são baixadas capas automaticamente, e nenhuma capa de jogo, ROM, firmware, chave ou conteúdo extraído é incorporado ao repositório, à CI ou aos releases.
