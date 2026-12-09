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
`mutants.py run <raiz> <n> <saída.json> -- <comando>` planta erros em `n` arquivos, um por vez,
e grava os diagnósticos; `mutants.py compare <referência.json> <candidato.json>` compara dois
servidores.

## Desempenho

Medido com `test/bench.py` numa cópia de um projeto Spring Boot 3 com Lombok (262 arquivos),
arquivo `AuthService.java`, os três servidores na mesma sessão: fast-java-ls (Java), o servidor
nativo (abaixo) e o jdtls 1.63 que o OpenIDEA instala (mesmas initialization-options do IDE,
mesmo JDK 25, agente do Lombok). Completion depois de `user.` (getters do Lombok); hover e
definition em `user`; depois um find references, 25 s parado e a memória medida. "Frio" é a
primeira abertura do projeto (sem cache); "quente", a segunda. Os três devolveram `getId` e
hover/definition não vazios na abertura quente.

| | Java | nativo | jdtls |
| --- | ---: | ---: | ---: |
| initialize | 0,14 s | < 0,01 s | 3,2 s |
| primeira completion útil (frio / quente) | 0,8 / 0,5 s | 3,6 / 0,5 s | 12,2 / 7,6 s |
| completion (mediana) | 65 ms | 0 ms | 81 ms |
| hover / definition (mediana) | 1 / 1 ms | 0 / 0 ms | 17 / 15 ms |
| find references | 1 ms | 2 ms | 324 ms |
| memória parada (RSS) | 313 MB | 31 MB | 463 MB |
| pico de memória (frio) | 795 MB | 254 MB | 1315 MB |
| pico de memória (quente) | 427 MB | 31 MB | 593 MB |

No nativo, a abertura fria e o pico de 254 MB são quase só do Maven calculando o classpath
(uma vez por `pom.xml`).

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

Recursos: os mesmos da versão Java: completion, hover (com javadoc), definition (projeto,
`-sources.jar`, `src.zip`), references, highlight, rename, symbols, signature help, code actions
(importar classe, remover import não usado, organizar imports) e diagnósticos.

Os diagnósticos não vêm do javac: o servidor nativo tem um verificador próprio, que só fala
quando tem certeza do tipo envolvido (em dúvida, cala). Ele cobre:
- sintaxe; tipo, anotação, import, variável, método ou campo não encontrado;
- número de argumentos errado (método e construtor), argumento de tipo incompatível quando só
  há um método com aquele nome, classe abstrata ou interface instanciada;
- tipos incompatíveis em declaração, atribuição e `return` (incluindo perda de precisão),
  `return` sem valor ou com valor em método `void`, falta de `return`, código inalcançável;
- exceção checada não tratada nem declarada (métodos e construtores);
- atribuição a variável `final`, variável local já definida, chamada a método `private` de outra
  classe, método de instância chamado de contexto estático, campo de instância em `record`;
- os mesmos lints da versão Java: `deprecation`/`removal`, `divzero`, `empty`, `fallthrough`,
  `finally`, `cast` (cast redundante) e `static`; e "import não usado".

Como o javac, quando o arquivo tem erro de sintaxe só os erros de sintaxe aparecem.

Não cobre: `unchecked`, inicialização definida (`variable might not have been initialized`),
resolução completa de sobrecarga e de inferência genérica (só o número de argumentos), e as
checagens de classe (método abstrato não implementado, `@Override` sem método, herança).
`test_incremental.py` não se aplica (não há build).

### Comparação com a versão Java

Em cópias de três projetos Spring Boot 3 com Lombok (262, 278 e 987 arquivos), com
`test/check_project.py`: abre cada arquivo, espera os diagnósticos e pede completion em até 15
chamadas `x.metodo(` por arquivo, conferindo se o método chamado aparece na lista. Memória do
processo e dos filhos.

| | Java | nativo |
| --- | ---: | ---: |
| tempo total (262 / 278 / 987 arquivos) | 185 / 444 / 1141 s | 55 / 22 / 200 s |
| pico de memória | 1365 / 3055 / 2578 MB | 259 / 249 / 251 MB |
| parado depois | 501 / 1780 / 1098 MB | 57 / 54 / 77 MB |
| erros falsos | 0 / 1001 / 0 | 0 / 0 / 0 |
| completion com o método certo | 98,4 / 92,9 / 99,9% | 97,9 / 99,1 / 99,3% |

O pico do nativo é o Maven calculando o classpath na primeira abertura (sem ele: 50–73 MB). O
projeto de 278 arquivos compila, mas a versão Java acusa 1001 erros nele (causa não investigada).

**Paridade dos diagnósticos**, com `test/mutants.py`: escolhe 40 arquivos de cada projeto e, em
cada um, planta um erro por vez (25 tipos: variável, método ou campo inexistente, argumento a
mais ou a menos, tipos incompatíveis, exceção não tratada, falta de `return`, código
inalcançável, `final` reatribuída, variável duplicada, import apagado, import não usado,
chamada deprecated, divisão por zero, `if` vazio, fall-through, cast redundante, membro estático
via instância...). `mutants.py run` grava os diagnósticos de cada servidor e `mutants.py compare`
conta, por tipo, quantos dos erros que a versão Java acusa o nativo também acusa na mesma linha:

| projeto | encontrados pelo nativo |
| --- | ---: |
| 262 arquivos | 476 de 477 |
| 987 arquivos | 672 de 674 |
| 278 arquivos | 610 de 612 |

As poucas linhas em que só o nativo acusa algo são erros reais que a versão Java não mostra
(usos de uma classe cujo import foi apagado, dentro de corpos de método) ou, no projeto de 278
arquivos, erros plantados que a versão Java perde por causa do build quebrado. Isso mede os 25
tipos plantados, não tudo que o javac acusa: veja acima o que o verificador não cobre.

## Limitações

- Gradle não é lido: em projetos Gradle só entram os jars de `lib/`.
- Sem formatação e sem refatorações além de rename. Renomear uma classe não renomeia o arquivo.
- Em arquivos com Lombok, a completion de identificadores soltos passa pelo caminho completo
  (com o processador do Lombok): ~150–200 ms. Completion de membros (`obj.`) fica em ~80 ms.
- Find references analisa os arquivos candidatos um a um: ~1 s em um projeto de 260 arquivos.
- A alternativa nativa do próprio OpenIDEA é o java-analyzer (instalável com um clique em
  Settings › Language Servers); ele também serve Run/Debug.
