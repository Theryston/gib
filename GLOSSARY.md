# Gib

Gib preserves file history so people can recover files and synchronize changes across devices.

## Language

**Storage**

A named backup destination that can hold multiple **Repositories**.

**Repository key**

The name that selects a **Repository** within a **Storage**.

**Repository**

The collection of retained **Snapshots** and the data needed to restore them. It has a persistent identity and is selected through a **Storage** and a **Repository key**.

**Backup source**

The filesystem tree rooted at the directory whose files Gib reads for a **Snapshot**.

**Snapshot**

A complete, restorable view of a **Backup source** at a recorded point in its history. Multiple **Snapshots** in a **Repository** can share unchanged data.

**Historical catalog**

The searchable view of file paths and revisions in retained **Snapshots**, including paths that have since been deleted.

**Live**

Gib’s continuous backup and synchronization mode. It uses the shared **Repository** to propagate changes across devices while retaining history and surfacing conflicts.

**Explore**

Gib’s interactive view for browsing the **Historical catalog** and selecting revisions to restore.
