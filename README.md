# PairTern

English · [简体中文](README.zh-CN.md)

PairTern is a Windows-first tool in development for solo developers who work with two AI assistants. The goal is to approve a task once, let one assistant carry it out within agreed limits, and have the other independently review the result in the original conversation.

## Current status

The first milestone (W01) provides a buildable Rust binary that exits immediately. AI integrations, commands, network access, and task scheduling are still planned.

See the [Windows development guide](docs/development.md) to build and check the project.

The repository and crate are named `pairtern`. The Windows binary is `pairtern.exe`. The proposed `ptern` shortcut is not installed. Distribution and licensing are still undecided.
