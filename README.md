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
    APP -->|"TCP direto, porta 47800"| HOST
```

1. **Host** (a máquina acessada) mostra um ID de 9 dígitos, gerado uma vez e guardado na pasta de
   configuração do usuário, e escuta na porta TCP 47800.
2. **Controlador** digita o ID. Na rede local o app encontra o host sozinho (broadcast UDP na porta
   47801); fora dela, informe também o endereço (`203.0.113.7` ou `host:porta`).
3. O host mostra **Aceitar / Recusar** com o nome e o IP de quem pede. Nada roda antes do aceite, e
   um ID errado é recusado sem perguntar nada.
4. Aceito, o controlador vira o *harness* do proxy do Claude Code: o Claude roda na sua máquina, com
   o seu login, e cada ferramenta que ele chama (`read`, `write`, `edit`, `bash`, `list`) executa no
   host. O host vê tudo ao vivo no registro de atividade e pode **encerrar a sessão** a qualquer
   momento.

As ferramentas seguem os nomes e formatos do DeepSeek Harness, então a compressão e a deduplicação
de resultados do proxy funcionam. Quando o proxy comprime um resultado, ele guarda o original em
`~/.claude-code-proxy/originals/` **na sua máquina**, e um `read` nesse caminho é atendido
localmente.

> **Sem criptografia por enquanto.** O tráfego entre as máquinas é TCP puro (frames JSON). Use em
> redes confiáveis ou por uma VPN. O protocolo isola o enquadramento (`protocol::read_frame` e
> `write_frame`) para que uma camada criptografada entre depois sem mudar o resto.

## Requisitos

- Na máquina que controla: o proxy do Claude Code (`PluginClaudeCodeHarness`, `npm start`) em
  `http://127.0.0.1:8788`, com o `claude` instalado e autenticado.
- Na máquina remota: só o RemoteClaudeDesk aberto. Permita a porta 47800 no firewall se o sistema
  perguntar.

## Instalação

Baixe o `.zip` da sua plataforma em [Releases](../../releases/latest).

- **macOS:** descompacte e mova `RemoteClaudeDesk.app` para Aplicativos. Na primeira vez, abra com
  clique direito → Abrir: o app tem assinatura ad hoc, não é notarizado pela Apple.
- **Windows:** descompacte e rode `RemoteClaudeDesk.exe`. O SmartScreen pode pedir "Executar assim
  mesmo".

**Atualização automática:** o app consulta as releases deste repositório ao abrir e a cada 6 horas.
Quando há versão nova, aparece **Atualizar para vX** na barra de status. O app baixa o executável
da plataforma, confere o SHA-256 publicado na release e o troca pelo atual. A nova versão entra ao
clicar em **Reiniciar**. Builds de desenvolvimento não se atualizam, e `RCD_NO_UPDATE=1` desliga a
verificação.

## Configuração (variáveis de ambiente)

| Variável | Padrão | Uso |
|---|---|---|
| `RCD_PROXY_URL` | `http://127.0.0.1:8788` | Proxy do Claude Code |
| `RCD_PROXY_TOKEN` | nenhum | Chave, se o proxy definir `CLAUDE_PROXY_TOKEN` |
| `RCD_MODEL` | `claude-opus-5-5` | Modelo inicial (também trocável na barra de status) |
| `RCD_EFFORT` | `high` | Esforço inicial: `low` a `max` |
| `RCD_PORT` | `47800` | Porta TCP do host |
| `RCD_ROOT` | pasta do usuário | Diretório de trabalho do host |
| `RCD_CONFIG_DIR` | pasta de configuração do sistema | Onde fica o ID (`identity.json`) |
| `RCD_NO_UPDATE` | — | Desliga a atualização automática |

## Desenvolvimento

```sh
cargo test -p rcd-core                                   # protocolo, ferramentas, host/controlador, agente
cargo run -p rcd-core --example proxy_smoke              # ponta a ponta contra o proxy real (usa a assinatura)
cargo run -p rcd-app                                     # o app
```

- `crates/rcd-core`: tudo o que não é janela, testado sem GPUI: protocolo, ID, descoberta na
  rede local, host (aceite, ferramentas, PTY), controlador, loop do agente e atualizador.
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
