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

The filesystem tree under a **Source root** whose files Gib reads for a **Snapshot**.

**Source root**

The directory that anchors a **Backup source** and defines the relative paths in its **Snapshots**.

**Project configuration**

A project's reusable defaults for selecting a **Repository** and running Gib commands.

**Snapshot**

A complete, restorable view of a **Backup source** at a recorded point in its history. Multiple **Snapshots** in a **Repository** can share unchanged data.

**Backup operation**

The work of capturing one new **Snapshot**, identified independently of the resulting **Snapshot** and carried across resumptions.

**Pending backup**

An unpublished **Backup operation** with saved progress in its **Repository**.

**Repository generation**

A committed view of the **Snapshot** inventory and the data needed to restore it, including the **Live head** when one exists.

**File permissions**

Recorded access metadata for an individual file in a **Snapshot**, including its execution or read-only status where applicable.

**Chunk**

A segment of file data identified by its content that can be shared across **Snapshots**.

**Pack**

An immutable unit of **Repository** storage that groups independently readable records, including **Chunks**.

**Historical catalog**

The searchable view of paths and revisions in retained **Snapshots**, including paths absent from the latest **Snapshot**.

**Path change record**

The committed description of how entries changed between a **Snapshot** and the preceding published **Snapshot** in its repository.

**Path revision**

A run of consecutive **Snapshots** in which a path has the same restorable entry. A restorable revision has a reference to that path in at least one retained **Snapshot** in the run.

**Live**

Gib’s continuous backup and synchronization mode. It uses the shared **Repository** to propagate changes across devices while retaining history and surfacing conflicts.

**Live head**

The shared **Snapshot** that represents the state published for synchronization through **Live**.

**Explore**

Gib’s interactive view for browsing the **Historical catalog** and selecting revisions to restore.
