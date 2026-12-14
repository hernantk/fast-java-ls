# CLAUDE.md

## Limpeza do target (Rust)

Os projetos Rust daqui têm cada um o seu `target/`: `launcher/target` e `native/target`.
Sempre que você compilar um deles (`cargo build`, `check`, `test`, `run` ou `clippy`):

- Antes de encerrar a tarefa, meça o `target/` de cada um:

  ```powershell
  foreach ($t in 'launcher\target','native\target') { if (Test-Path $t) { "{0:N1} GB  {1}" -f ((Get-ChildItem $t -Recurse -Force -File -ErrorAction SilentlyContinue | Measure-Object Length -Sum).Sum / 1GB), $t } }
  ```

- Se um deles passar de **10 GB**, rode `cargo clean` dentro dessa pasta (`launcher` ou `native`)
  e diga ao usuário quanto espaço foi liberado.
- Não limpe enquanto um build estiver rodando ou um binário estiver em execução a partir do `target/`.
- Numa worktree (`.claude/worktrees/...`) o `target/` é só dela: se não for mais compilar ali,
  rode `cargo clean` antes de terminar.
