# fast-java-ls

Language server (LSP) para Java, feito para ser rápido em projetos Maven com Spring e Lombok.
Usa o próprio javac (API `com.sun.source`) dentro do processo, sem Eclipse nem OSGi.

## Como funciona

- **Classpath**: lido do Maven (`dependency:build-classpath`, primeiro offline) e guardado em
  cache. Só é recalculado quando um `pom.xml` muda.
- **Build em segundo plano**: o projeto é compilado para uma pasta de cache, com todos os
  annotation processors das dependências (Lombok, MapStruct...). Depois disso, cada arquivo é
  analisado sozinho contra essas classes, o que leva dezenas de ms.
- **Build incremental**: um manifesto guarda o tamanho e a data de cada fonte e as classes que
  cada uma gerou. Na abertura, e quando arquivos mudam fora do editor, só os fontes alterados são
  recompilados, e as classes dos removidos são apagadas. O build completo só roda sem build
  anterior, quando o classpath ou a versão do Java mudam, ou quando mais de 30% dos arquivos
  mudaram. Classes de arquivos que usam um arquivo alterado não são recompiladas: elas continuam
  descrevendo os próprios membros, e cada arquivo aberto é checado a partir do fonte.
- **Contextos javac reaproveitados** (`JavacTaskPool`, o mesmo do JShell): parse ~15 ms,
  análise ~50 ms. Depois de cada tarefa, as classes do projeto saem do contexto
  (`PoolHygiene`), e só as do JDK e das bibliotecas ficam em cache.
- **Lombok** roda dentro do processo, só nos arquivos que o usam.
- **Cache** em `%LOCALAPPDATA%\fast-java-ls` (ou `FJLS_CACHE`): classpath, classes compiladas,
  fontes extraídas dos `-sources.jar` e stubs. Nada é escrito no repositório.
- **Launcher nativo** (`fast-java-ls.exe`, Rust): acha um JDK 21+ e inicia o servidor com CDS
  (Class Data Sharing): o arquivo é criado na primeira sessão e acelera as seguintes.

## Recursos

- Diagnósticos do javac (com lint) ao digitar, e "import não usado".
- Completion: membros, identificadores no escopo, classes do índice com import automático,
  pacotes, imports, palavras-chave, e snippets de método.
- Hover com assinatura e javadoc (inclusive do JDK, via `src.zip`).
- Go to definition e declaration: projeto, `-sources.jar` das dependências, `src.zip` do JDK,
  ou um stub gerado quando não há fonte.
- Find references, document highlight, rename (só símbolos do projeto).
- Document symbols, workspace symbols, signature help.
- Code actions: importar classe não resolvida, remover import não usado, organizar imports.

## Instalação

Requisitos: um JDK 21 ou mais novo (o OpenIDEA já traz um Temurin 25) e Rust/cargo.

```powershell
powershell -ExecutionPolicy Bypass -File install.ps1 -RegisterOpenIDEA
```

O script compila o servidor e o launcher, instala os dois em `%LOCALAPPDATA%\fast-java-ls\bin` e,
com `-RegisterOpenIDEA`, grava `%APPDATA%\ai.l0ng.openidea\languages\java.toml`. Reinicie o
OpenIDEA depois.

Esse `java.toml` substitui a definição Java embutida do OpenIDEA por inteiro: é a mesma definição
(versão 0.1.59) com o fast-java-ls como primeiro servidor. Para voltar ao padrão, apague o arquivo.

### Run/Debug

Enquanto o fast-java-ls está instalado, o jdtls (que é `fallback`) não inicia. Run continua
funcionando: sem jdtls, o OpenIDEA compila com Maven/Gradle e lê o classpath do modelo de build.
O depurador Java, porém, roda dentro do jdtls ou do java-analyzer. O `java.toml` declara o
java-analyzer ao lado do fast-java-ls, limitado a `folding-range`: instale-o em
**Settings › Languages & Frameworks › Language Servers** e o OpenIDEA passa a depurar com
`java-analyzer dap`, enquanto completion, diagnósticos e o resto continuam com o fast-java-ls.
Sem o java-analyzer instalado, escolha outro servidor nessa mesma tela
(**Language server for Java**) para os projetos que precisar depurar.

### Variáveis de ambiente

| Variável | Uso |
| --- | --- |
| `FJLS_JAVA_HOME` | JDK usado pelo launcher (senão: runtimes do OpenIDEA, `JAVA_HOME`, `C:\Program Files\...`, `~/.jdks`) |
| `FJLS_JAVA_OPTS` | opções extras da JVM, por exemplo `-Xmx1g` |
| `FJLS_CACHE` | pasta de cache |
| `FJLS_DEBUG` | log detalhado no stderr |
| `FJLS_NO_POOL` | desliga os contextos javac reaproveitados |

## Testes

```powershell
python test/test_features.py "$env:LOCALAPPDATA\fast-java-ls\bin\fast-java-ls.exe"
python test/bench.py <rótulo> <raiz> <arquivo.java> user. -- <comando do servidor>
```

`test_features.py` abre o projeto de exemplo em `test/sample` (Maven + Lombok) e confere 16
recursos; `FJLS_TEST_ROOT` e `FJLS_TEST_FILE` apontam para outro projeto.
`test_incremental.py <pasta-temporária> -- <comando>` copia o projeto de exemplo, edita, apaga e
cria arquivos na cópia e confere o build incremental.
`smoke.py` abre alguns arquivos de qualquer projeto e mostra os erros de cada um.
`bench.py` mede o tempo até a primeira completion útil, latências e memória.
`check_project.py <raiz> [--calls N] -- <comando>` abre todos os arquivos de um projeto que
compila: conta erros (todos falsos), a cobertura de tipagem da completion e a memória.
`probe.py` mostra o hover de cada nome das linhas escolhidas, para achar onde a tipagem falha.

## Desempenho

Medido com `test/bench.py` num projeto Spring Boot 3 com Lombok (262 arquivos), arquivo
`AuthService.java`, comparando com o jdtls 1.63 que o OpenIDEA instala (mesmas
initialization-options do IDE, mesmo JDK 25, agente do Lombok), os dois na segunda abertura do
projeto. Completion depois de `user.` (getters do Lombok); hover e definition em `user`; depois
um find references, 25 s parado e a memória medida. Os dois devolveram `getId` e
hover/definition não vazios.

| | fast-java-ls | jdtls |
| --- | ---: | ---: |
| initialize | 0,15 s | 3,1 s |
| primeira completion útil | 0,5 s | 11,7 s |
| completion (mediana) | 73 ms | 85 ms |
| hover / definition (mediana) | 1 ms | 18 / 15 ms |
| memória parada (RSS) | 289 MB | 1195 MB |
| pico de memória | 708 MB | 1359 MB |
| heap vivo após GC | 61 MB | 230 MB |

Num projeto Spring Boot de 987 arquivos, medido numa cópia:

| abertura | tempo de build | pico de memória |
| --- | ---: | ---: |
| sem build anterior (completo) | 29,8 s | 756 MB |
| 5 arquivos alterados (incremental) | 2,4 s | 435 MB |
| nada alterado | — | ~200–460 MB |

Parado, ele fica em ~280 MB.

Como a memória fica baixa:
- o build do projeto na abertura é pulado quando nada mudou, e é incremental quando poucos
  arquivos mudaram;
- depois de 15 s sem trabalho, o servidor roda um GC completo, e a JVM devolve o heap livre ao
  sistema (`MinHeapFreeRatio=10`, `MaxHeapFreeRatio=30`);
- só o compilador C1 da JVM: o C2 gastava centenas de MB durante o build, sem ganho de
  latência mensurável.

Não há teto de heap. Para pôr um, use `FJLS_JAVA_OPTS=-Xmx1g`.

## Servidor nativo (Rust, sem JVM)

`native/` é uma segunda implementação, em Rust, para gastar menos memória: não sobe JVM nem
javac. Instale com `install.ps1 -Native` (gera `fast-java-ls-native.exe` ao lado do outro;
com `-RegisterOpenIDEA` o OpenIDEA passa a usá-lo).

Como funciona:
- **Parser**: tree-sitter-java, por arquivo, a cada edição.
- **Índice só de nomes**: classes do JDK lidas do `lib/ct.sym` (na versão do `pom.xml`), dos
  jars do classpath e dos fontes do projeto (inclusive `generated-sources`). Os membros de
  uma classe só são lidos (do `.class` ou do fonte) quando alguém pede.
- **Tipagem própria**: genéricos, inferência de tipo de método, lambdas, `var`, diamond,
  pattern matching, records, enums, classes locais e Lombok emulado (`@Getter`, `@Setter`,
  `@Data`, `@Value`, `@Builder`, construtores, loggers, `@With`).
- O classpath vem do Maven do mesmo jeito (cache em `%LOCALAPPDATA%\fast-java-ls\native`). Na
  primeira abertura de um projeto o Maven roda uma vez; depois, só quando o `pom.xml` muda.
- Ainda precisa de um JDK instalado (para `ct.sym` e `src.zip`), mas não o executa.

Recursos: os mesmos de completion, hover (com javadoc), definition (projeto, `-sources.jar`,
`src.zip`), references, highlight, rename, symbols e signature help. Diferenças em relação à
versão Java:
- diagnósticos só de sintaxe e de tipos, anotações e imports não encontrados: sem os erros de
  tipo do javac (método inexistente, tipos incompatíveis) e sem lint;
- sem "import não usado" e sem organizar imports; a única code action é importar uma classe;
- `test_incremental.py` não se aplica (não há build).

Medido em cópias de dois projetos Spring Boot 3 com Lombok, com `test/check_project.py`, que
abre cada arquivo, espera os diagnósticos e pede completion em até 5 chamadas `x.metodo(` por
arquivo (memória do processo e dos filhos, classpath já em cache):

| | Java | nativo |
| --- | ---: | ---: |
| 262 arquivos: tempo total | 79–114 s | 2,1 s |
| 262 arquivos: pico de memória | 1187–1316 MB | 45 MB |
| 262 arquivos: parado depois | 394–497 MB | 45 MB |
| erros falsos | 0 | 0 |

No `bench.py` (mesmo arquivo e passos da tabela de desempenho acima): primeira completion útil
em 0,5 s, completion/hover/definition em 0–1 ms, memória parada 30 MB (Java 289 MB, jdtls
1195 MB). Na primeira abertura, com o Maven calculando o classpath, o pico chega a 252 MB, quase
tudo do Maven, e a primeira completion útil sai em 3,5 s.

Com 15 chamadas por arquivo, a completion depois do ponto ofereceu o método chamado em 97–99%
dos casos nos três projetos medidos (262, 278 e 987 arquivos); o que falta são sobretudo method
references com genéricos e nomes de classe totalmente qualificados no meio de expressões.

## Limitações

- Gradle não é lido: em projetos Gradle só entram os jars de `lib/`.
- Sem formatação e sem refatorações além de rename. Renomear uma classe não renomeia o arquivo.
- Em arquivos com Lombok, a completion de identificadores soltos passa pelo caminho completo
  (com o processador do Lombok): ~150–200 ms. Completion de membros (`obj.`) fica em ~80 ms.
- Find references analisa os arquivos candidatos um a um: ~1 s em um projeto de 260 arquivos.
- A alternativa nativa do próprio OpenIDEA é o java-analyzer (instalável com um clique em
  Settings › Language Servers); ele também serve Run/Debug.
