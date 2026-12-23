<div align="center">

<img src="packaging/macos/AppIcon512.png" alt="Ícone do RemoteClaudeDesk" width="128" height="128">

# RemoteClaudeDesk

**Acesso remoto por ID, como o AnyDesk, mas operado pelo Claude.**<br>
Você conversa com o Claude na sua máquina, e ele lê, edita e executa comandos na máquina remota.

[![CI/CD](https://github.com/baku01/RemoteClaudeDesk/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/baku01/RemoteClaudeDesk/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/baku01/RemoteClaudeDesk?label=release&color=d97757)](https://github.com/baku01/RemoteClaudeDesk/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/baku01/RemoteClaudeDesk/total?color=d97757)](https://github.com/baku01/RemoteClaudeDesk/releases)
![Plataformas](https://img.shields.io/badge/plataformas-macOS%20%7C%20Windows-555)
![Rust](https://img.shields.io/badge/Rust-GPUI-b7410e?logo=rust)
![Claude Code](https://img.shields.io/badge/Claude%20Code-CLI-d97757)
[![Licença MIT](https://img.shields.io/badge/licen%C3%A7a-MIT-blue)](Cargo.toml)

[Instalação](#instalação) · [Primeiros passos](#primeiros-passos) · [Como funciona](#como-funciona) · [Recursos](#recursos-em-detalhe) · [Configuração](#configuração) · [Desenvolvimento](#desenvolvimento)

<br>

<img src="docs/screenshots/thread.png" alt="O Claude trabalhando num computador remoto: thread, editor e árvore de arquivos" width="900">

</div>

## Visão geral

O RemoteClaudeDesk liga dois computadores pelo ID, como o AnyDesk, mas não transmite vídeo. Quem
controla conversa com o **Claude, rodando na própria máquina**, e cada ferramenta que ele usa
(ler, editar, buscar, rodar comandos, mexer em planilhas e documentos e, se permitido, usar a tela)
**executa no computador remoto**. A pessoa do outro lado aprova a conexão, acompanha tudo ao vivo e
pode encerrar quando quiser.

- **Conexão por ID de 9 dígitos**, direta e criptografada (QUIC), sem servidor intermediário.
- **Claude Code CLI** com a sua conta do Claude, ou a **API da Anthropic** com a sua chave.
- **Interface nativa em Rust** ([GPUI](https://gpui.rs)): thread do Claude, editor com os arquivos
  remotos, árvore de arquivos e terminal remoto interativo.
- **Aceite explícito** com código de verificação, **modos de acesso** aplicados pelo host e
  registro de atividade ao vivo.
- **Office sem Office:** lê e altera `.xlsx` e `.docx` e lê PDF direto no host.
- **Controle da tela opcional**, por acessibilidade (UI Automation e AX), com capturas só quando
  necessário.
- **Transferência de arquivos**, **conversas salvas** que podem ser retomadas e **atualização
  automática**.

## Capturas de tela

| Tela inicial | Pedido de acesso no host |
|---|---|
| <img src="docs/screenshots/home.png" alt="Tela inicial com o ID, a conexão e o cartão do Claude" width="440"> | <img src="docs/screenshots/approval.png" alt="Diálogo de aceite com o código de verificação" width="440"> |
| **Conversa com ferramentas** | **Conversas salvas** |
| <img src="docs/screenshots/tools.png" alt="Ferramentas executadas no computador remoto" width="440"> | <img src="docs/screenshots/history.png" alt="Conversa salva aberta para leitura" width="440"> |

## Instalação

Baixe o `.zip` da sua plataforma na [última release](https://github.com/baku01/RemoteClaudeDesk/releases/latest).

| Plataforma | Arquivo | Como instalar |
|---|---|---|
| macOS (Apple Silicon) | `RemoteClaudeDesk-<versão>-macos-apple-silicon.zip` | Descompacte e mova `RemoteClaudeDesk.app` para Aplicativos. Na primeira vez, clique com o botão direito → **Abrir**. |
| macOS (Intel) | `RemoteClaudeDesk-<versão>-macos-intel.zip` | Igual ao anterior. |
| Windows (x64) | `RemoteClaudeDesk-<versão>-windows-x64.zip` | Descompacte e rode `RemoteClaudeDesk.exe`. O SmartScreen pode pedir "Executar assim mesmo". |

O app do macOS é assinado com um certificado próprio do projeto
(`packaging/macos/release-cert.pem`) e não é notarizado pela Apple.

### Requisitos

**No computador que controla**, um destes:

- **Claude Code CLI** (recomendado), instalado e com login feito:

  ```sh
  curl -fsSL https://claude.ai/install.sh | bash    # ou: npm install -g @anthropic-ai/claude-code
  claude                                            # entre na sua conta (/login) e saia
  ```

  O app procura o `claude` no `PATH` do seu shell de login e nos locais dos instaladores
  (`~/.local/bin`, `~/.claude/local`, Homebrew, npm). Num lugar incomum, informe o caminho em
  `RCD_CLAUDE_PATH`.
- **Uma chave da API da Anthropic** ([console.anthropic.com](https://console.anthropic.com)),
  cobrada por token.

**No computador remoto:** só o RemoteClaudeDesk aberto. Ele não precisa de Claude, Office ou
Python.

**Permissões**, pedidas ao abrir o app. O que faltar aparece na tela inicial, com o botão que
resolve:

- **macOS:** Rede Local e as pastas Mesa, Documentos e Transferências. Para o controle da tela,
  também Acessibilidade e Gravação de Tela (o botão "Permitir" do cartão abre os pedidos; reabra o
  app depois de ativar).
- **Windows:** a regra de entrada no firewall, que pede confirmação de administrador. O controle da
  tela não pede permissão extra.

## Primeiros passos

1. **No computador remoto**, abra o app e informe o **ID de 9 dígitos** da tela inicial a quem vai
   acessar.
2. **No seu computador**, confira o cartão **Claude** da tela inicial. Ele deve mostrar
   "Claude Code *x.y.z* pronto" ou, no modo API, "chave aceita".
3. Digite o ID em **Conectar a outro computador** e clique em **Conectar**.
4. **No remoto**, confira se o **código de verificação** é igual nas duas telas e clique em
   **Aceitar acesso**. Se quiser, marque também "permitir controlar a tela".
5. **Converse com o Claude.** Peça, por exemplo, "liste os arquivos grandes da pasta Downloads" ou
   "corrija a fórmula da coluna C de vendas.xlsx". Cada ferramenta aparece na thread com o
   resultado, e o host vê tudo no registro de atividade.
6. Escolha **modelo**, **esforço** e **modo de acesso** na barra abaixo do campo de mensagem. O
   remoto pode **Encerrar a sessão** a qualquer momento.

## Como funciona

```mermaid
flowchart TB
    subgraph Sua["Seu computador (controlador)"]
        APP["RemoteClaudeDesk"] <-->|"stream-json (stdin/stdout)<br>ferramentas via MCP"| CLI["Claude Code CLI<br>(claude -p)"]
        APP -.->|"ou HTTPS"| API["API da Anthropic"]
    end
    subgraph Remota["Computador remoto (host)"]
        HOST["RemoteClaudeDesk"] --> FS["Arquivos, comandos, Office e tela"]
    end
    APP <-->|"QUIC direto e criptografado (UDP 47800)"| HOST
    APP -.->|"só endereços"| DHT["DHT pública do BitTorrent"]
    HOST -.->|"só endereços"| DHT
```

1. **O host mostra um ID de 9 dígitos.** O ID vem de uma chave Ed25519 gerada uma vez e guardada na
   pasta de configuração do usuário, então só quem tem a chave responde por ele.
2. **O controlador digita só o ID**, sem endereço, e o app tenta todos os caminhos ao mesmo tempo:
   - rede local e IPv6 direto;
   - *hole punching* IPv4: os dois descobrem o endereço público por STUN e se encontram na DHT;
   - porta aberta no roteador (UPnP, PCP, NAT-PMP);
   - se um dos NATs for simétrico, o "paradoxo do aniversário".

   Os caminhos que respondem nos dois sentidos disputam a conexão, e fica o primeiro que a completa;
   um caminho que trava não segura os outros. Os endereços da última sessão são tentados na hora
   (`known_addresses.json`), então reconectar não espera a busca, nem em outra sub-rede.
3. **O host decide.** Ele vê **Aceitar / Recusar** com o nome de quem pede, o tipo de caminho e um
   **código de verificação**, que aparece igual na tela do controlador. Nada roda antes do aceite.
4. **O Claude trabalha.** Ele roda no controlador, e cada ferramenta que chama (`read`, `write`,
   `edit`, `bash`, `list`, `grep`, `glob`, as de Office e as de tela) executa no host. O host vê
   tudo ao vivo e pode **encerrar a sessão** a qualquer momento.

### Onde o Claude roda

No cartão **Claude** da tela inicial você escolhe entre duas opções. A escolha vale a partir da
próxima conexão.

**Claude Code CLI** (padrão) usa o `claude` instalado no seu computador, com a sua conta e a sua
assinatura do Claude. A integração segue a do Claude Agent SDK e do T3 Code:

- **Processo:** o app inicia `claude -p` no modo `stream-json`, com um processo por conversa.
- **Ferramentas:** o app as oferece como um **servidor MCP dentro do próprio processo**. O CLI
  envia `tools/list` e `tools/call` como mensagens de controle, e o app executa cada chamada no
  host.
- **O que fica desligado:** as ferramentas próprias do CLI, os servidores MCP, as configurações, o
  CLAUDE.md e as skills do seu computador. Tudo isso descreve a sua máquina, não a remota.
- **Streaming:** texto, raciocínio e consumo chegam à thread enquanto o modelo escreve.
- **Sessão:** o CLI guarda a conversa numa sessão própria. O ID dessa sessão é salvo com a
  conversa, então **Retomar** continua de onde parou.
- **Cancelar** encerra o processo. A próxima mensagem continua a mesma sessão (`--resume`).

**API da Anthropic** faz chamadas diretas à Messages API, cobradas por token na sua chave. A chave
fica só neste computador, em `claude.json` na pasta de configuração, com permissão de leitura só do
seu usuário. Para gastar menos, o app:

- pede *cache automático*: o histórico já enviado é relido a 10% do preço a cada pedido, enquanto a
  conversa não fica parada mais de 5 minutos;
- corta resultados de ferramentas em 50 mil caracteres (~12 mil tokens) e orienta o Claude a ler
  arquivos em partes;
- mantém só as 3 imagens mais recentes no histórico. As antigas viram uma nota, em lotes de 5, para
  o cache se refazer uma vez por lote e não a cada captura;
- em sobrecarga (429/529), tenta de novo até 3 vezes.

Nos dois modos:

- cada turno termina com uma linha de consumo: tokens de entrada (com a parte lida do cache), de
  saída e o total da conversa;
- o esforço padrão é `medium`. Com `high` ou mais, o Claude pensa mais a cada pedido, e o
  raciocínio conta como saída.

## Recursos em detalhe

### Modos de acesso

Quem controla escolhe, no menu ao lado do campo de mensagem, o que o Claude pode fazer, como nos
*harnesses* (Codex, opencode). O modo vai em cada pedido e **o host aplica**, porque só ele
resolve caminhos no próprio disco. Vale a partir da próxima ferramenta, mesmo no meio de um turno.

| Modo | Arquivos | `bash` |
|---|---|---|
| **Somente leitura** | lê e pesquisa; nada é alterado | macOS: roda no *sandbox* do sistema sem poder escrever. Windows: bloqueado |
| **Escrita na pasta** (padrão) | altera só dentro da pasta da sessão e da pasta temporária; links e `..` são resolvidos antes | macOS: mesmo *sandbox*, escrevendo só nessas pastas. Windows: **não fica preso** (não há *sandbox* equivalente), e o menu avisa |
| **Acesso total** | sem restrição | sem restrição |

O *sandbox* do macOS é o Seatbelt (`sandbox-exec`), o mesmo que o Codex usa. O perfil do shell do
usuário roda uma vez fora dele só para ler o `PATH`. Em "Somente leitura" as ações na tela
(`screen_act`) também são recusadas. O terminal interativo e o editor são da pessoa, não do
Claude, e não passam pelo modo.

### Busca e documentos do Office

- `grep` e `glob`: busca em conteúdo e por nome com as bibliotecas do ripgrep, respeitando o
  `.gitignore`. Mais barato do que ler arquivos inteiros.
- `read` de um `.docx` ou `.pdf` devolve o texto (títulos como `#`, tabelas como `| a | b |`, páginas
  do PDF marcadas); de um `.xlsx`, as abas e as primeiras linhas.
- `xlsx_read`: abas com o intervalo usado, células de um intervalo com o endereço de cada uma
  (`C2: =B2*2 → 62`, fórmula e último valor calculado) ou as células que contêm um texto.
- `xlsx_write`: grava células por endereço (texto, número, verdadeiro/falso, fórmula ou vazio) e
  mantém o resto da planilha (formatação, outras abas). Cria o arquivo ou a aba se faltar. As
  fórmulas são calculadas quando o Excel ou o LibreOffice abrem o arquivo.
- `docx_write`: cria um documento, acrescenta parágrafos (nos estilos de título do próprio
  documento, inclusive os em português) ou troca um texto dentro de um parágrafo. Só o
  `word/document.xml` muda: tabelas, imagens e o resto do arquivo são copiados como estão.
- `todo`: uma lista de tarefas que o Claude mantém em trabalhos longos e que aparece na conversa.

Nada disso precisa de Office ou Python no host. Gravações vão para um arquivo ao lado e são
renomeadas por cima, então uma falha nunca deixa meio arquivo.

### Imagens

O Claude vê imagens de duas formas, as duas tratadas em Rust (`rcd_core::images`), sem outro
programa:

- **`read` de uma imagem** no host (PNG, JPEG, GIF, WebP, BMP ou TIFF, reconhecida pelo conteúdo e
  não pelo nome) devolve a própria imagem, com uma linha sobre ela (formato, tamanho, como foi
  enviada). Um arquivo com nome de imagem que não é uma (uma página de erro salva como `.png`) é
  explicado como tal.
- **Anexos na mensagem**: cole com ⌘V / Ctrl+V, arraste arquivos para o campo de mensagem ou use o
  botão de imagem. Até 20 por mensagem; vão antes do texto, como a documentação de visão recomenda.

A política é a do Claude Code: até 2000×2000 px e 3,75 MB (5 MB em base64), a imagem vai como
está, byte a byte. Maior que isso, é reduzida para caber (com a orientação EXIF aplicada) e
recodificada: JPEG continua JPEG, o resto vira PNG; ainda pesada, vira JPEG com qualidade 80, 60, 40
e 20, e por fim com 1000 px de largura. Depois, o que passar de 512 KB ganha a melhor qualidade JPEG
que caiba em 512 KB, achada em 5 passos. Os tokens de uma imagem dependem só dos pixels (cerca de
`⌈largura/28⌉ × ⌈altura/28⌉`), então isso reduz o envio sem mudar o custo. Quando o tamanho muda, o
Claude recebe a nota `[Image: original WxH, displayed at wxh. Multiply coordinates by N…]` para
converter coordenadas.

### Baixar e enviar arquivos

Na árvore de arquivos, cada item mostra ao passar o mouse um botão para **baixar** (arquivo ou pasta
inteira) para a pasta Downloads deste computador, com um nome novo se já existir (`nome (1).ext`).
As pastas mostram também um botão para **enviar** arquivos para elas. Também dá para arrastar
arquivos e pastas do Finder ou do Explorer para uma pasta da árvore (soltos fora de uma pasta, vão
para a pasta da sessão), ou usar o botão de envio no topo da árvore.

Cada arquivo viaja num stream QUIC próprio, com os bytes como estão: o Claude e o terminal não
esperam atrás de um arquivo grande, e até 4 arquivos de uma pasta vão ao mesmo tempo. Os dois lados
gravam num arquivo oculto ao lado e só o renomeiam no fim, então um envio cancelado ou interrompido
não deixa meio arquivo com o nome certo. Envios obedecem ao modo de acesso, como as gravações do
Claude; o host vê cada arquivo no registro de atividade, e encerrar a sessão interrompe tudo. O
progresso aparece embaixo da árvore, com botão de cancelar; um download concluído abre a pasta ao
clicar.

### Conversas salvas

Toda conversa é salva ao fim de cada turno, mesmo interrompido ou com erro, em
`sessions/<id>/` na pasta de configuração: `session.json` (título, computador, datas, mensagens,
tokens) e `messages.json` (o histórico no formato da Messages API, com as imagens). Os arquivos são
gravados ao lado e renomeados por cima, com permissão só do seu usuário.

Na tela inicial, **Conversas salvas** lista as mais recentes. Clicar abre a conversa para leitura,
sem conexão; **Retomar** conecta ao computador dela e, depois de aceita, o Claude continua de onde
parou, com o histórico inteiro (no Claude Code CLI, na mesma sessão do CLI). O ícone de lixeira apaga a conversa.

### Controle da tela (opcional)

No diálogo de aceite, o host pode marcar **"Também permitir controlar a tela"**. Só então o Claude
recebe três ferramentas a mais, para programas sem linha de comando (instaladores, Office, ajustes):

- `screen_state`: lista as janelas abertas e os elementos numerados da janela em foco (botões, campos,
  caixas de seleção, menus, textos), lidos da árvore de acessibilidade (UI Automation no Windows,
  AX no macOS). É texto, normalmente algumas centenas de tokens.
- `screen_act`: várias ações numa chamada (abrir um programa, arquivo ou endereço, clicar, mover o
  mouse, digitar, teclas como `ctrl+s`, rolar, arrastar, trazer janela para a frente, esperar).
  `open` acha o programa pelo nome usual ("Excel", "Calculadora"; no Windows também pelo menu
  Iniciar, no macOS também pelo Spotlight) e espera a janela abrir. Um clique num **número de elemento** é feito pela própria
  acessibilidade (Invoke/Toggle/Select no Windows, `AXPress` no macOS), sem mexer no ponteiro; o
  mouse só entra quando o elemento não oferece essa ação ou quando o alvo é um ponto de uma captura.
  A resposta traz só o que mudou na janela.
- `screenshot`: captura reduzida para no máximo 1280×800 (cerca de 1.300 tokens), para o que a
  árvore não mostra; com `region`, um zoom em resolução cheia num trecho da última captura.

A janela do próprio RemoteClaudeDesk nunca é listada. Enquanto o controle vale, o host vê um aviso
e o botão **"Retirar controle da tela"**, que desliga o recurso na hora (inclusive no meio de uma
sequência de ações) sem encerrar a sessão. O pedido de administrador do Windows (UAC) e a tela
bloqueada não podem ser controlados: quem está no host precisa clicar.

A leitura das janelas segue o [Windows-MCP](https://github.com/CursorTouch/Windows-MCP) e o
[MacosUseSDK](https://github.com/mediar-ai/MacosUseSDK); as ações por elemento e as respostas só
com o que mudou seguem o [cua-driver](https://github.com/trycua/cua); a redução das capturas segue
o computer-use-demo da Anthropic. Todos MIT; os trechos adaptados citam a origem no código.

## Segurança e privacidade

**Sem relay.** Os dados da sessão só andam diretamente entre os dois computadores, por QUIC (TLS 1.3
com as chaves dos dois aparelhos). A DHT e os servidores STUN só veem uns poucos bytes de endereços.
O custo disso: quando os **dois** lados estão atrás de NAT simétrico, ou numa rede que bloqueia UDP,
não existe caminho direto, e o app diz isso em vez de conectar. O indicador na barra de status mostra
o tipo de rede deste computador.

**Starlink:** funciona por IPv6 direto ou por *hole punching* (o CGNAT dela costuma ser "NAT fácil").
Quedas de poucos segundos na troca de satélite não mudam o que o app publica nem derrubam a sessão,
que aguenta até 45 s sem resposta. Se o endereço público do **host** mudar no meio da sessão, é preciso
conectar de novo.

**Contra falsificação:** o controlador só aceita a chave que corresponde ao ID digitado e lembra a
chave de cada host já acessado (`known_hosts.json`); uma chave diferente para o mesmo ID é recusada.

## Atualização automática

O app consulta as releases deste repositório ao abrir e a cada 6 horas.
Quando há versão nova, aparece **Atualizar para vX** na barra de status. O app baixa o executável
da plataforma, confere o SHA-256 publicado na release e o troca pelo atual. A nova versão entra ao
clicar em **Reiniciar**. Builds de desenvolvimento não se atualizam, e `RCD_NO_UPDATE=1` desliga a
verificação.

No macOS o app troca o `.app` inteiro, que vem assinado com o certificado do projeto. O macOS liga
Acessibilidade e Gravação de Tela a essa assinatura, então as permissões continuam valendo depois
de cada atualização. Apps atualizados até a v0.1.7 trocavam só o executável e eram assinados de
novo, em modo ad hoc, nesta máquina. Nesses, aparece **Reinstalar vX** uma vez; depois disso,
clique em **Permitir** no cartão de permissões, ative de novo e reabra o app.

A chave privada do certificado fica no secret `MACOS_SIGNING_KEY` do repositório. Sem ela, o CI
recusa publicar uma release para macOS.

## Configuração

Tudo se ajusta pela interface. As variáveis de ambiente abaixo servem para casos especiais e
prevalecem sobre a interface.

| Variável | Padrão | Uso |
|---|---|---|
| `RCD_BACKEND` | o escolhido no app | `cli` ou `anthropic` |
| `RCD_CLAUDE_PATH` | procurado no `PATH` | Caminho do executável `claude` |
| `ANTHROPIC_API_KEY` | nenhum | Chave da API, quando nenhuma foi salva no app |
| `ANTHROPIC_BASE_URL` | `https://api.anthropic.com` | Endereço da API |
| `RCD_MODEL` | `claude-opus-5-5` | ID do modelo inicial. A lista no app vem do próprio Claude Code CLI ou da API |
| `RCD_EFFORT` | `medium` | Esforço inicial: `low`, `medium`, `high`, `xhigh` ou `max` |
| `RCD_PORT` | `47800` | Porta UDP do app (se estiver ocupada, usa qualquer uma livre) |
| `RCD_ROOT` | pasta do usuário | Diretório de trabalho do host |
| `RCD_CONFIG_DIR` | pasta de configuração do sistema | Onde ficam o ID (`identity.json`), a escolha do Claude (`claude.json`), as conversas salvas (`sessions/`) e a pasta de trabalho do CLI (`claude-code/`) |
| `RCD_NO_UPDATE` | — | Desliga a atualização automática |

## Desenvolvimento

```sh
cargo test -p rcd-core                          # protocolo, rede, ferramentas, host/controlador, agente
cargo run -p rcd-core --example claude_smoke    # ponta a ponta com o Claude real (CLI, ou API com RCD_BACKEND=anthropic)
cargo run -p rcd-app                            # o app
```

| Crate | Conteúdo |
|---|---|
| `crates/rcd-core` | Tudo o que não é janela, testado sem GPUI. Inclui protocolo, ID e rede (`net`: STUN, DHT, hole punching, mapeamento de porta, QUIC). Também descoberta na rede local, host (aceite, ferramentas, PTY) e controlador. E ainda o agente (`agent`: API da Anthropic; `agent/cli`: Claude Code CLI), permissões e atualizador. |
| `crates/rcd-app` | A interface em GPUI: thread, editor, árvore, terminal, transferências e diálogo de aceite. |

Os testes de ponta a ponta (`crates/rcd-core/tests/e2e.rs`) sobem host e controlador reais na
mesma máquina. Eles também exercitam o agente contra uma Messages API falsa e contra um `claude`
falso que fala o `stream-json` do CLI.

No macOS, o build usa a feature `runtime_shaders` do GPUI e precisa só das Command Line Tools. No
Windows, precisa do Windows SDK (o `fxc.exe`). Se o GPUI não o encontrar, defina `GPUI_FXC_PATH`.

## Releases

São automáticas. Cada push na `main` que passa nas verificações vira uma release: o workflow
`CI/CD` calcula a próxima versão a partir da última tag, compila macOS (Apple Silicon e Intel) e
Windows com essa versão embutida, cria a tag e publica a release com os `.zip` e os executáveis
que o atualizador usa. Pull requests só passam pelas verificações.

- **Patch por padrão:** `v0.1.0` → `v0.1.1` → `v0.1.2`.
- **Minor ou major:** em Actions → CI/CD → *Run workflow*, escolha `minor` ou `major`. Outra
  opção é subir `version` em `Cargo.toml`, que funciona como piso: com `1.0.0` lá, a próxima
  release é `v1.0.0`.
- **Sem release:** inclua `[skip release]` na primeira linha da mensagem do commit. Mudanças só em `.md` também não
  geram release.

Para ver qual seria a próxima versão: `scripts/next-version.sh` (com as tags atualizadas, `git
fetch --tags`).

## Licença

MIT. Veja o campo `license` em [`Cargo.toml`](Cargo.toml).
