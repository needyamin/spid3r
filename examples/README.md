# Spid3r Examples Directory

A curated collection of runnable sample programs, native GUI applications, and multi-threaded web servers written in Spid3r.

---

## 📂 Subdirectories

| Directory | Description | Readme / Guide |
| :--- | :--- | :--- |
| [freestanding/](freestanding/) | **Freestanding AOT Sample**: Minimal `--freestanding` entry compiled for bare-metal / custom targets. | [freestanding/hello.matrix](freestanding/hello.matrix) |

---

## 📜 Core Language Examples

Every `.matrix` file in this directory demonstrates a specific language capability and can be run directly with `spid3r run <filename>` (with the exception of `math_util.matrix`, which is a library module imported by `modules.matrix`):

| File | Topic | Description |
| :--- | :--- | :--- |
| `hello.matrix` | Basics | Minimal "Hello, World!" program. |
| `variables.matrix` | Types & Variables | Variable declarations, scoping, and type inference. |
| `conditions.matrix` | Control Flow | `if`, `elif`, and `else` conditional expressions. |
| `loops.matrix` | Iteration | `for`, `while`, loop ranges, and `break`/`continue`. |
| `functions.matrix` | Functions | First-class functions, closures, recursion, and return values. |
| `higher_order.matrix` | Functional | Map, filter, reduce, and higher-order function composition. |
| `class.matrix` | OOP | Classes, constructors (`fn new()`), fields, and methods. |
| `interface.matrix` | Interfaces | Defining interfaces and implementing them (`implements`). |
| `error_handling.matrix` | Exceptions | `try`, `catch`, `finally`, `throw`, and `ok`/`err` results. |
| `tasks.matrix` | Concurrency | Asynchronous task spawning, parallelism, and task join. |
| `channel.matrix` | Channels | CSP-style channel communication between concurrent tasks. |
| `modules.matrix` | Modularization | Code organization, file imports, and namespace aliasing. |
| `math_util.matrix` | Modules | Shared utility functions module imported by other examples (library module; no `fn main()`). |
| `server_report.matrix` | Scripting | Automation script generating server metric summaries. |
| `web_service.matrix` | Services | Networking simulation and structured payload dispatch. |

### Data Structures (`docs/DATA_STRUCTURES.md`)
| File | Collection Type |
| :--- | :--- |
| `list.matrix` | Dynamic array / list |
| `map.matrix` | Hash map / dictionary |
| `set.matrix` | Hash set |
| `stack.matrix` | LIFO stack |
| `queue.matrix` | FIFO queue |
| `linked_list.matrix` | Singly linked list |
| `bst.matrix` | Binary search tree |
| `heap.matrix` | Priority queue / binary heap |
| `graph.matrix` | Directed / undirected graph |

---

## ⚡ Running Examples

Run any runnable example using the default bytecode virtual machine (`--engine vm`):
```bash
spid3r run examples/hello.matrix
```

Run on the tree-walk semantic oracle interpreter:
```bash
spid3r run --engine tree examples/hello.matrix
```

Run the entire example test suite:
```bash
spid3r test
```
