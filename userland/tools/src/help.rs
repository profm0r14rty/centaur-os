//! One help record per utility, also the source for the generated reference.

/// Help for one utility.
pub struct Help {
    /// Command name.
    pub name: &'static str,
    /// Reference chapter.
    pub category: &'static str,
    /// Usage line.
    pub usage: &'static str,
    /// One-line summary.
    pub summary: &'static str,
    /// Flags, semicolon separated.
    pub flags: &'static str,
}

/// Every utility in `/bin`.
pub const TOOLS: &[Help] = &[
    Help {
        name: "grep",
        category: "Text",
        usage: "grep [-i] [-v] [-n] [-c] [-l] [-F] PATTERN [FILE...]",
        summary: "Search lines with the linear-time Thompson NFA engine.",
        flags: "-i ignore case; -v invert; -n line numbers; -c count; -l files only; -F literal",
    },
    Help {
        name: "sort",
        category: "Text",
        usage: "sort [-r] [-n] [-k N]",
        summary: "Sort stdin lines, optionally by a whitespace field.",
        flags: "-r reverse; -n numeric; -k N key field",
    },
    Help {
        name: "uniq",
        category: "Text",
        usage: "uniq [-c]",
        summary: "Collapse consecutive duplicate lines.",
        flags: "-c prefix each line with its count",
    },
    Help {
        name: "wc",
        category: "Text",
        usage: "wc [-l] [-w] [-c]",
        summary: "Count lines, words, and bytes on stdin.",
        flags: "-l lines; -w words; -c bytes",
    },
    Help {
        name: "head",
        category: "Text",
        usage: "head [-n N] [FILE...]",
        summary: "Print the first N lines (default 10).",
        flags: "-n N line count",
    },
    Help {
        name: "tail",
        category: "Text",
        usage: "tail [-n N] [FILE...]",
        summary: "Print the last N lines (default 10).",
        flags: "-n N line count",
    },
    Help {
        name: "cut",
        category: "Text",
        usage: "cut -d DELIM -f LIST",
        summary: "Select delimiter-separated fields.",
        flags: "-d DELIM delimiter; -f LIST e.g. 1,3-5",
    },
    Help {
        name: "tr",
        category: "Text",
        usage: "tr [-d] SET1 [SET2]",
        summary: "Translate or delete characters; sets accept a-z ranges.",
        flags: "-d delete instead of translate",
    },
    Help {
        name: "diff",
        category: "Text",
        usage: "diff OLD NEW",
        summary: "Myers shortest-edit-script line diff.",
        flags: "exit 0 when equal, 1 when different",
    },
    Help {
        name: "find",
        category: "Files",
        usage: "find [PATH...] [-name GLOB] [-type f|d]",
        summary: "Walk a subtree and print matching paths.",
        flags: "-name GLOB; -type f|d",
    },
    Help {
        name: "tree",
        category: "Files",
        usage: "tree [PATH]",
        summary: "Print a directory tree.",
        flags: "",
    },
    Help {
        name: "du",
        category: "Files",
        usage: "du [-a] [PATH...]",
        summary: "Report recursive directory sizes.",
        flags: "-a include every entry",
    },
    Help {
        name: "df",
        category: "Files",
        usage: "df",
        summary: "Report the memory-backed initramfs capacity.",
        flags: "",
    },
    Help {
        name: "which",
        category: "Files",
        usage: "which NAME...",
        summary: "Locate a program under /bin.",
        flags: "",
    },
    Help {
        name: "carc",
        category: "Files",
        usage: "carc create|append|list|extract ARCHIVE [PATH...]",
        summary: "Create, list, or extract an uncompressed CARC archive.",
        flags: "create ARCHIVE PATH...; append ...; list ARCHIVE; extract ARCHIVE [DIR]",
    },
    Help {
        name: "less",
        category: "Misc",
        usage: "less [--cat]",
        summary: "Page stdin when an input device is available.",
        flags: "--cat print everything",
    },
    Help {
        name: "env",
        category: "Misc",
        usage: "env",
        summary: "Print the process environment.",
        flags: "",
    },
    Help {
        name: "sleep",
        category: "Misc",
        usage: "sleep DURATION",
        summary: "Sleep for seconds or a duration such as 250ms.",
        flags: "",
    },
    Help {
        name: "kill",
        category: "Misc",
        usage: "kill --handle N",
        summary: "Terminate a process capability; job control is a shell builtin.",
        flags: "--handle N capability handle",
    },
    Help {
        name: "watch",
        category: "Misc",
        usage: "watch [-n SECONDS] [-c COUNT] COMMAND...",
        summary: "Re-run a command line and show its screen.",
        flags: "-n interval; -c count",
    },
    Help {
        name: "ctop",
        category: "Misc",
        usage: "ctop [--once] [-n N]",
        summary: "Full-screen process, memory, and Hoofprint view.",
        flags: "--once one screen; -n N refresh count (0 = forever)",
    },
    Help {
        name: "hwinfo",
        category: "System",
        usage: "hwinfo",
        summary: "Print CPU, memory, ACPI, PCI, storage, USB, and input details.",
        flags: "",
    },
    Help {
        name: "logcat",
        category: "System",
        usage: "logcat",
        summary: "Print the kernel log ring, including records hidden by the boot splash.",
        flags: "",
    },
];

/// Find help for `name`.
pub fn find(name: &str) -> Option<&'static Help> {
    TOOLS.iter().find(|tool| tool.name == name)
}

/// Print help for `name`; returns false when the command is unknown.
pub fn print(name: &str) -> bool {
    let Some(help) = find(name) else {
        return false;
    };
    centaurlib::println!("{}: {}", help.name, help.summary);
    centaurlib::println!("usage: {}", help.usage);
    if !help.flags.is_empty() {
        centaurlib::println!("flags: {}", help.flags);
    }
    true
}
