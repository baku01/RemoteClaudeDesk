# RemoteClaudeDesk

Acesso remoto por ID, como o AnyDesk, mas sem vídeo: em vez de ver a tela do outro computador,
você conversa com o **Claude Code rodando na sua máquina**, e ele lê, edita e executa comandos
**na máquina remota**. Há também um terminal remoto interativo. Interface nativa em Rust com
[GPUI](https://gpui.rs), no layout do Delta: thread do Claude, editor com os arquivos remotos e
árvore de arquivos. Funciona no macOS e no Windows.

## Como funciona

```mermaid
flowchart TB
    subgraph Sua["Sua máquina (controlador)"]
        APP["RemoteClaudeDesk"] -->|"POST /v1/messages (SSE)"| PROXY["Proxy do Claude Code (127.0.0.1:8788)"]
    end
    subgraph Remota["Máquina remota (host)"]
        HOST["RemoteClaudeDesk"] --> FS["Arquivos, comandos e shell"]
    end
    APP <-->|"QUIC direto e criptografado (UDP 47800)"| HOST
    APP -.->|"só endereços"| DHT["DHT pública do BitTorrent"]
    HOST -.->|"só endereços"| DHT
```

1. **Host** (a máquina acessada) mostra um ID de 9 dígitos. O ID vem de uma chave Ed25519 gerada uma
   vez e guardada na pasta de configuração do usuário, então só quem tem a chave responde por ele.
2. **Controlador** digita só o ID, sem endereço, e o app procura em todos os caminhos ao mesmo tempo:
   rede local, IPv6 direto, *hole punching* IPv4 (os dois descobrem o endereço público por STUN e se
   encontram na DHT), porta aberta no roteador (UPnP, PCP, NAT-PMP) e, se um dos NATs for simétrico,
   o "paradoxo do aniversário". Fica o primeiro caminho que responder.
3. O host mostra **Aceitar / Recusar** com o nome de quem pede, o tipo de caminho e um **código de
   verificação**, que aparece igual na tela do controlador. Nada roda antes do aceite.
4. Aceito, o controlador vira o *harness* do proxy do Claude Code: o Claude roda na sua máquina, com
   o seu login, e cada ferramenta que ele chama (`read`, `write`, `edit`, `bash`, `list`, `grep`,
   `glob` e as de Office) executa no host. O host vê tudo ao vivo no registro de atividade e pode **encerrar a sessão** a qualquer
   momento.

**Proxy ou API da Anthropic.** No cartão "Claude" da tela inicial você escolhe onde o Claude roda:

- **Proxy do Claude Code** (padrão): usa a sua assinatura do Claude. O proxy mantém a sessão do
  Claude Code com cache e comprime resultados grandes.
- **API da Anthropic**: chamadas diretas à Messages API, cobradas por token na sua chave (crie uma
  em console.anthropic.com). A chave fica só neste computador, em `claude.json` na pasta de
  configuração, com permissão de leitura só do seu usuário. Para gastar menos, o app pede *cache
  automático* (o histórico já enviado é relido a 10% do preço a cada pedido, enquanto a conversa
  não fica parada mais de 5 minutos), corta resultados de ferramentas em 50 mil caracteres (~12 mil
  tokens) e orienta o Claude a ler arquivos em partes. Das imagens (capturas de tela e arquivos
  lidos), só as 3 mais recentes continuam no histórico: as antigas viram uma nota, em lotes de 5, para o cache se refazer uma vez
  por lote e não a cada captura. Em sobrecarga (429/529) tenta de novo até 3 vezes.

A escolha vale a partir da próxima conexão. Nos dois modos, cada turno termina com uma linha de
consumo: tokens de entrada (com a parte lida do cache, que custa 10%), de saída e o total da
conversa. O esforço padrão é `medium`, o mesmo que a API usa no Opus 5.5; `high` ou mais faz o
Claude pensar mais a cada pedido, e o raciocínio é cobrado como saída.

As ferramentas seguem os nomes e formatos do DeepSeek Harness, então a compressão e a deduplicação
de resultados do proxy funcionam. Quando o proxy comprime um resultado, ele guarda o original em
`~/.claude-code-proxy/originals/` **na sua máquina**, e um `read` nesse caminho é atendido
localmente.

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
parou, com o histórico inteiro. O ícone de lixeira apaga a conversa.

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

**Sem relay.** Os dados da sessão só andam diretamente entre os dois computadores, por QUIC (TLS 1.3
com as chaves dos dois aparelhos). A DHT e os servidores STUN só veem uns poucos bytes de endereços.
O custo disso: quando os **dois** lados estão atrás de NAT simétrico, ou numa rede que bloqueia UDP,
não existe caminho direto, e o app diz isso em vez de conectar. O indicador na barra de status mostra
o tipo de rede deste computador.

**Contra falsificação:** o controlador só aceita a chave que corresponde ao ID digitado e lembra a
chave de cada host já acessado (`known_hosts.json`); uma chave diferente para o mesmo ID é recusada.

## Requisitos

- Na máquina que controla: o proxy do Claude Code (`PluginClaudeCodeHarness`, `npm start`) em
  `http://127.0.0.1:8788`, com o `claude` instalado e autenticado, **ou** uma chave da API da
  Anthropic.
- Na máquina remota: só o RemoteClaudeDesk aberto.
- **Permissões**, pedidas ao abrir o app (o que faltar aparece na tela inicial, com o botão que
  resolve): no macOS, Rede Local e as pastas Mesa, Documentos e Transferências; no Windows, a regra
  de entrada no firewall (pede confirmação de administrador). Para o controle da tela no macOS,
  também Acessibilidade e Gravação de Tela (o botão "Permitir" do cartão abre os pedidos; reabra o
  app depois de ativar). No Windows o controle da tela não pede permissão extra.

## Instalação

Baixe o `.zip` da sua plataforma em [Releases](../../releases/latest).

- **macOS:** descompacte e mova `RemoteClaudeDesk.app` para Aplicativos. Na primeira vez, abra com
  clique direito → Abrir: o app é assinado com um certificado próprio do projeto
  (`packaging/macos/release-cert.pem`), não é notarizado pela Apple.
- **Windows:** descompacte e rode `RemoteClaudeDesk.exe`. O SmartScreen pode pedir "Executar assim
  mesmo".

**Atualização automática:** o app consulta as releases deste repositório ao abrir e a cada 6 horas.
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

## Configuração (variáveis de ambiente)

| Variável | Padrão | Uso |
|---|---|---|
| `RCD_BACKEND` | o escolhido no app | `proxy` ou `anthropic`; prevalece sobre a escolha no app |
| `RCD_PROXY_URL` | `http://127.0.0.1:8788` | Proxy do Claude Code |
| `RCD_PROXY_TOKEN` | nenhum | Chave, se o proxy definir `CLAUDE_PROXY_TOKEN` |
| `ANTHROPIC_API_KEY` | nenhum | Chave da API, quando nenhuma foi salva no app |
| `ANTHROPIC_BASE_URL` | `https://api.anthropic.com` | Endereço da API |
| `RCD_MODEL` | `claude-opus-5-5` | Modelo inicial (também trocável na barra de status) |
| `RCD_EFFORT` | `medium` | Esforço inicial: `low` a `max` |
| `RCD_PORT` | `47800` | Porta UDP do app (se estiver ocupada, usa qualquer uma livre) |
| `RCD_ROOT` | pasta do usuário | Diretório de trabalho do host |
| `RCD_CONFIG_DIR` | pasta de configuração do sistema | Onde ficam o ID (`identity.json`), a escolha do Claude (`claude.json`) e as conversas salvas (`sessions/`) |
| `RCD_NO_UPDATE` | — | Desliga a atualização automática |

## Desenvolvimento

```sh
cargo test -p rcd-core                                   # protocolo, ferramentas, host/controlador, agente
cargo run -p rcd-core --example proxy_smoke              # ponta a ponta contra o proxy real (usa a assinatura)
cargo run -p rcd-app                                     # o app
```

- `crates/rcd-core`: tudo o que não é janela, testado sem GPUI: protocolo, ID, rede (`net`:
  STUN, DHT, hole punching, mapeamento de porta, QUIC), descoberta na rede local, host (aceite,
  ferramentas, PTY), controlador, loop do agente, permissões e atualizador.
- `crates/rcd-app`: a interface em GPUI (thread, editor, árvore, terminal e diálogo de aceite).

No macOS, o build usa a feature `runtime_shaders` do GPUI e precisa só das Command Line Tools.
No Windows, precisa do Windows SDK (o `fxc.exe`); se o GPUI não o encontrar, defina
`GPUI_FXC_PATH`.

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
