# ---------------------------------------------------------------------------
# VENDORED FILE — the body below the marker is byte-identical to the source.
#
# Source: "omarchy-tailnet-files" (Two-Pane File Browser plugin for the
# Tailscale desktop), bin/tailfiles, the AGENT_PL raw string (lines
# 1018-1263), Copyright (c) the plugin authors, MIT License.
# Clone of record on this machine:
#   /Users/cortexuvula/.hermes/projects/taildrop-browser/omarchy-tailnet-files
# Full license text, provenance and the sha256 pin of the unmodified body:
#   src-tauri/agents/THIRD_PARTY.md
#
# Deviations from the plugin original (complete list):
#   1. This attribution header (Perl comments — semantically inert; the
#      length-prefixed framing below measures THIS file as sent, so the
#      header costs nothing on the wire beyond its bytes).
#   2. Transfer pipeline reliability fixes (Decision 1A, 2026-12-15):
#      - Added `EINTR` to `use Errno` and looped `syswrite` in `cmd_recv` `F`
#        handling, advancing by the actual byte count written, retrying `EINTR`,
#        failing on zero-byte writes or errors, and verifying exact staged
#        `stat($f)` byte length before `close` and placement (Finding #2).
#      - Added an `END` block calling `drop_stage(@$UNDO) if $UNDO` so
#        unexpected Perl exceptions (`die`) still clean up owned staging
#        through held directory handles (Finding #21).
#   3. Cooperative post-Z placement cancellation (Holistic Finding #6):
#      - Added `check_cancel` (non-blocking buffered `read` on STDIN)
#        checked before every placement/merge mutation in `place_in`; on `X`
#        or EOF, `place_in` stops starting new mutations, unwinds cleanly,
#        runs `drop_stage`, flushes STDOUT, and emits `K` instead of `Z`.
#   4. Handle-pinned remote delete with (dev, ino) home/ancestor guard
#      (Audit Bugs #2 & #3):
#      - Added `cmd_delete` verb collecting `(dev, ino)` of `$HOME` and all
#        ancestors up to `/`, validating every target and descended directory
#        non-followingly before any deletion (exit 5, zero removals on match),
#        and recursively removing contents strictly through held dir handles.
#   5. Staging reliability & SIGXFSZ handling (Audit Bugs #16, #17, #18, #19):
#      - Set `$SIG{XFSZ} = 'IGNORE'` so `RLIMIT_FSIZE` returns `EFBIG` to
#        `syswrite` into checked cleanup (#18).
#      - Fixed `check_stage` to evaluate `names_in($S)` in list context so a
#        non-empty stage dir is always rejected (#16).
#      - Tracked cleanup failures in `remove_at` / `drop_stage` / `drop_raw_stage`,
#        disclosing retained stage path on stderr and exiting with status `7`
#        across normal, error, and cancel paths (#17).
#      - Guarded the `mkdir($stage)` -> `$UNDO` window with `$UNDO_RAW` (#19).
#   6. Full-project audit fixes (2026-12-17, Audit Bugs #12, #63, #64):
#      - Allowed inherited `S_ISGID` (`02000`) on stage dirs in `check_stage`
#        and `drop_raw_stage` via `($mode & 05777) == 0700` while still
#        rejecting `S_ISUID`, `S_ISVTX`, and group/other bits (#12).
#      - Deduplicated open parent dirfds and closed target dirfds after
#        `scan_protected` in `cmd_delete`, re-verifying `(dev, ino)` on reopen
#        to avoid `EMFILE` on multi-item deletes (#63).
#      - Included `EOPNOTSUPP` / `ENOTSUP` in `unsafe_fs()` so non-atomic
#        filesystems report rc 22 in `cmd_rename` (#64).
#   The patched body is sha256-pinned in THIRD_PARTY.md and browser/agent.rs.
#
# Invocation framing (plugin-exact, AGENT_CMD; see browser/agent.rs):
#   remote command = the FIXED string
#     perl -e 'my $n = <STDIN>; defined $n or exit 2; read(STDIN, my $c, $n)
#              == $n or exit 2; eval $c; die $@ if $@; exit 0'
#   stdin = "<byte-length of this file>\n" + this file + NUL-terminated
#   fields; the first field is the verb. Nothing user-controlled ever
#   reaches the remote shell (paths travel as stdin data — plugin invariant
#   §4.9, report.md §1.4).
# ---------------------------------------------------------------------------

use strict; use warnings;
use Fcntl qw(O_RDONLY O_WRONLY O_CREAT O_EXCL O_NOFOLLOW O_NONBLOCK F_GETFL F_SETFL :mode);
use Errno qw(EEXIST ENOENT EINVAL ENOSYS EINTR EAGAIN EWOULDBLOCK);
use IO::Handle ();
use POSIX ();
use Config;
binmode STDIN; binmode STDOUT;
$SIG{PIPE} = 'DEFAULT';
$SIG{XFSZ} = 'IGNORE';

# A receive that doesn't finish removes the folder it made (relative to the
# destination folder it holds open; rm never follows a symlink).
my $UNDO;
my $UNDO_RAW;
my $CANCELLED = 0;
my $CLEANUP_FAILED = 0;
sub bail {
    print STDERR $_[0], "\n";
    drop_stage(@$UNDO) if $UNDO;
    drop_raw_stage(@$UNDO_RAW) if $UNDO_RAW;
    my $code = $_[1] || 1;
    $code = 7 if $CLEANUP_FAILED && $code != 9;
    exit($code);
}
END {
    drop_stage(@$UNDO) if $UNDO;
    drop_raw_stage(@$UNDO_RAW) if $UNDO_RAW;
    $? = 7 if $CLEANUP_FAILED && $? != 9;
}
$SIG{HUP} = $SIG{TERM} = sub { bail("stopped", 130) };
sub field { local $/ = "\0"; my $f = <STDIN>; defined $f && chop($f) eq "\0" or bail("short input", 2); $f }
sub rec { print @_ }
sub check_cancel {
    return 1 if $CANCELLED;
    # read() shares PerlIO's buffer with field() and the bootstrap. A raw
    # sysread/select pair misses X already prefetched alongside the final Z.
    my $flags = fcntl(STDIN, F_GETFL, 0);
    defined $flags or bail("Can't inspect cancellation input ($!)", 2);
    fcntl(STDIN, F_SETFL, $flags | O_NONBLOCK)
        or bail("Can't poll cancellation input ($!)", 2);
    my $buf = '';
    my $r = read(STDIN, $buf, 1);
    my $err = $! + 0;
    STDIN->clearerr();
    fcntl(STDIN, F_SETFL, $flags)
        or bail("Can't restore cancellation input ($!)", 2);
    return 0 if !defined($r) && ($err == EINTR || $err == EAGAIN || $err == EWOULDBLOCK);
    $CANCELLED = 1;
    return 1;
}

# rename relative to two open folders; $excl refuses to replace anything.
my $NR;
if ($^O eq 'linux') {
    my $a = $Config{archname};
    $NR = $a =~ /^x86_64/ ? 316 : $a =~ /^(aarch64|riscv64|loongarch64)/ ? 276 : $a =~ /^arm/ ? 382
        : $a =~ /^i[3-6]86/ ? 353 : $a =~ /^(ppc64|powerpc64)/ ? 357 : $a =~ /^s390x/ ? 347 : undef;
}
sub rename_at {
    my ($sfd, $s, $dfd, $d, $excl) = @_;
    my $r;
    if ($^O eq 'darwin') { $r = syscall(488, $sfd + 0, "$s", $dfd + 0, "$d", $excl ? 4 : 0) }
    elsif (defined $NR) { $r = syscall($NR, $sfd + 0, "$s", $dfd + 0, "$d", $excl ? 1 : 0) }
    else { $! = ENOSYS; return 0 }
    return $r == 0;
}
my $EOPNOTSUPP = eval { Errno::EOPNOTSUPP() };
my $ENOTSUP    = eval { Errno::ENOTSUP() };
sub unsafe_fs {
    my $e = $! + 0;
    $e == EINVAL
        || $e == ENOSYS
        || (defined $EOPNOTSUPP && $e == $EOPNOTSUPP)
        || (defined $ENOTSUP && $e == $ENOTSUP)
}

sub fd_of { my $fd = fileno($_[0]); defined $fd or bail("perl here is too old (needs 5.22 or newer)", 9); $fd }

# Open folder $name inside the folder held by $ph, only if it is a real
# folder and the one that was checked (same device and inode).
sub open_dir_at {
    my ($ph, $name) = @_;
    chdir($ph) or return;
    my @l = lstat($name) or return;
    S_ISDIR($l[2]) or return;
    opendir(my $h, $name) or return;
    my @s = stat($h) or return;
    ($s[0] == $l[0] && $s[1] == $l[1]) or return;
    return $h;
}
sub names_in { my $h = shift; rewinddir($h); sort grep { $_ ne '.' && $_ ne '..' } readdir($h) }

# Remove everything inside the folder held by $h, through held handles only.
# Returns 1 when every entry was removed cleanly, 0 if any removal failed.
sub remove_at {
    my ($h, $depth) = @_;
    return 0 if ($depth || 0) > 512;
    my $ok = 1;
    for my $n (names_in($h)) {
        if (!chdir($h)) { $ok = 0; last }
        my @l = lstat($n);
        if (!@l) {
            $ok = 0 if $! + 0 != ENOENT;
            next;
        }
        if (S_ISDIR($l[2])) {
            my $c = open_dir_at($h, $n);
            if (!$c) { $ok = 0; next }
            $ok = 0 unless remove_at($c, ($depth || 0) + 1);
            closedir($c);
            if (!chdir($h)) { $ok = 0; last }
            if (!rmdir($n) && $! + 0 != ENOENT) { $ok = 0 }
        } else {
            if (!unlink($n) && $! + 0 != ENOENT) { $ok = 0 }
        }
    }
    return $ok;
}
# Empty the stage held by $S, then remove its name from $D only while that
# name still is this very folder. Track failures and disclose retained stage.
sub drop_stage {
    my ($D, $name, $S, $dst_path) = @_;
    $UNDO = undef;
    $UNDO_RAW = undef;
    my $ok = remove_at($S);
    if (!chdir($D)) {
        $ok = 0;
    } else {
        my @l = lstat($name); my @s = stat($S);
        if (@l) {
            if (@s && $l[0] == $s[0] && $l[1] == $s[1]) {
                if (!rmdir($name) && $! + 0 != ENOENT) { $ok = 0 }
            } else {
                $ok = 0;
            }
        } elsif ($! + 0 != ENOENT) {
            $ok = 0;
        }
    }
    if (!$ok) {
        $CLEANUP_FAILED = 1;
        my $loc = defined($dst_path) ? "$dst_path/$name" : $name;
        print STDERR "staging cleanup failed; retained stage: $loc\n";
    }
    return $ok;
}
# Provisional non-recursive cleanup for the window between mkdir($stage) and
# handle verification / $UNDO assignment (Audit Bug #19).
sub drop_raw_stage {
    my ($D, $name, $dst_path) = @_;
    $UNDO_RAW = undef;
    return 1 unless defined($D) && defined($name);
    if (!chdir($D)) {
        $CLEANUP_FAILED = 1;
        my $loc = defined($dst_path) ? "$dst_path/$name" : $name;
        print STDERR "staging cleanup failed; retained stage: $loc\n";
        return 0;
    }
    my @l = lstat($name);
    return 1 if !@l && $! + 0 == ENOENT;
    if (!@l || !S_ISDIR($l[2]) || $l[4] != $> || ($l[2] & 05777) != 0700) {
        $CLEANUP_FAILED = 1;
        my $loc = defined($dst_path) ? "$dst_path/$name" : $name;
        print STDERR "staging cleanup refused after stage changed; retained stage: $loc\n";
        return 0;
    }
    if (!rmdir($name) && $! + 0 != ENOENT) {
        $CLEANUP_FAILED = 1;
        my $loc = defined($dst_path) ? "$dst_path/$name" : $name;
        print STDERR "staging cleanup failed; retained stage: $loc\n";
        return 0;
    }
    return 1;
}
# The stage this copy just made: owned by this account, private, empty.
sub check_stage {
    my $S = shift;
    my @s = stat($S) or return 0;
    my @e = names_in($S);
    return $s[4] == $> && ($s[2] & 05777) == 0700 && @e == 0;
}
sub open_top { my $p = shift; opendir(my $h, $p) or bail("Can't open $p: $!", 3); fd_of($h); $h }

# ---- send: stream the selected items, never following a symlink.
sub size_at {
    my ($ph, $name) = @_;
    chdir($ph) or return 0;
    my @l = lstat($name) or return 0;
    return $l[7] if S_ISREG($l[2]);
    return 0 unless S_ISDIR($l[2]);
    my $h = open_dir_at($ph, $name) or return 0;
    my $t = 0; $t += size_at($h, $_) for names_in($h);
    return $t;
}
sub send_at {
    my ($ph, $name, $rel) = @_;
    chdir($ph) or bail("lost the folder of $rel", 6);
    my @l = lstat($name);
    if (!@l) { bail("$rel disappeared while copying", 6) }
    if (S_ISLNK($l[2])) {
        my $t = readlink($name);
        defined $t ? rec("L", "$rel\0$t\0") : rec("S");
    } elsif (S_ISDIR($l[2])) {
        my $h = open_dir_at($ph, $name) or bail("$rel changed while copying", 6);
        rec("D", "$rel\0", ($l[2] & 07777), "\0$l[9]\0");
        for my $k (names_in($h)) {
            if ($k =~ /[\x00-\x1f\x7f]/) { rec("S"); next }
            send_at($h, $k, "$rel/$k");
        }
        closedir($h);
    } elsif (S_ISREG($l[2])) {
        chdir($ph);
        sysopen(my $f, $name, O_RDONLY | O_NOFOLLOW | O_NONBLOCK) or bail("$rel changed while copying ($!)", 6);
        my @s = stat($f);
        (@s && S_ISREG($s[2]) && $s[0] == $l[0] && $s[1] == $l[1]) or bail("$rel changed while copying", 6);
        my $left = $s[7];
        rec("F", "$rel\0", ($s[2] & 07777), "\0$s[9]\0$left\0");
        while ($left > 0) {
            my $n = sysread($f, my $buf, $left < 262144 ? $left : 262144);
            defined $n && $n > 0 or bail("$rel got shorter while copying", 6);
            print $buf; $left -= $n;
        }
        close($f);
    } else {
        rec("S");
    }
}
sub cmd_send {
    my $parent = field(); my $count = field();
    my @names = map { field() } 1 .. $count;
    my $P = open_top($parent);
    my $total = 0; $total += size_at($P, $_) for @names;
    rec("T", "$total\0");
    send_at($P, $_, $_) for @names;
    rec("Z");
}

# ---- recv: write a stream into a new private folder inside $dst, then
# move its items into place, then remove it. The folder is held open from
# the moment it is made until it is gone, and never looked up by name again.
sub cmd_recv {
    my $dst = field(); my $stage = field(); my $mode = field();
    my $D = open_top($dst);
    chdir($D) or bail("Can't enter $dst", 3);
    umask(077);
    mkdir($stage, 0700) or bail("Can't write to $dst ($!)", 3);
    $UNDO_RAW = [$D, $stage, $dst];
    my $S = open_dir_at($D, $stage) or bail("The new folder in $dst changed", 6);
    check_stage($S) or bail("The new folder in $dst was swapped for another one", 6);
    $UNDO_RAW = undef;
    $UNDO = [$D, $stage, $S, $dst];
    # If this computer goes away while the reply is being written, still
    # remove the stage (through its handle) before exiting.
    $SIG{PIPE} = sub { $SIG{PIPE} = 'IGNORE'; bail("stopped", 141) };
    my @stack = (["", $S]);
    my $close = sub {   # a finished folder gets its mode and time
        my $x = pop(@stack);
        chdir($x->[2]) or return;
        chmod(($x->[3] & 0777) | 0700, $x->[4]); utime($x->[5], $x->[5], $x->[4]);
    };
    while (1) {
        my $t; read(STDIN, $t, 1) == 1 or bail("short input", 2);
        last if $t eq "Z";
        my $p = field();
        my ($par, $name) = $p =~ m{^(?:(.*)/)?([^/]+)$} or bail("bad name", 2);
        $par = "" unless defined $par;
        ($name ne '.' && $name ne '..') or bail("bad name", 2);
        $close->() while @stack > 1 && $stack[-1][0] ne $par;
        $stack[-1][0] eq $par or bail("out of order: $p", 2);
        my $ph = $stack[-1][1];
        chdir($ph) or bail("lost a folder", 6);
        if ($t eq "D") {
            my $m = field(); my $mt = field();
            @stack < 512 or bail("folders nested too deeply", 2);
            mkdir($name, 0700) or bail("Can't create $p ($!)", 1);
            my $h = open_dir_at($ph, $name) or bail("$p changed", 6);
            push @stack, [$p, $h, $ph, $m, $name, $mt];
        } elsif ($t eq "F") {
            my $m = field(); my $mt = field(); my $expected = field();
            my $left = $expected;
            sysopen(my $f, $name, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, 0600) or bail("Can't create $p ($!)", 1);
            while ($left > 0) {
                my $n = read(STDIN, my $buf, $left < 262144 ? $left : 262144);
                defined $n && $n > 0 or bail("short input", 2);
                my $off = 0;
                while ($off < $n) {
                    my $w = syswrite($f, $buf, $n - $off, $off);
                    if (!defined $w) {
                        next if $! == EINTR;
                        bail("Can't write $p ($!)", 1);
                    }
                    $w > 0 or bail("short write on $p", 1);
                    $off += $w;
                }
                $left -= $n;
            }
            my @st = stat($f) or bail("Can't stat $p ($!)", 1);
            $st[7] == $expected or bail("short file $p (expected $expected, got $st[7])", 1);
            chmod($m & 0777, $f); utime($mt, $mt, $f);
            close($f) or bail("Can't write $p ($!)", 1);
        } elsif ($t eq "L") {
            my $target = field();
            symlink($target, $name) or bail("Can't create $p ($!)", 1);
        } else {
            bail("bad record", 2);
        }
    }
    $close->() while @stack > 1;
    local $| = 1;
    $CANCELLED = 0;
    place_in($S, $D, "", $mode eq "replace");
    drop_stage($D, $stage, $S, $dst);
    rec($CANCELLED ? "K" : "Z");
    exit 7 if $CLEANUP_FAILED;
}

# ---- place: move the stage's items into $dst. Without replace, an atomic
# rename that refuses to replace anything; with replace, files and links
# replace files and links atomically and folders merge into real folders.
sub place_in {
    my ($sh, $dh, $rel, $replace, $depth) = @_;
    for my $n (names_in($sh)) {
        return if check_cancel();
        my $r = $rel eq "" ? $n : "$rel/$n";
        chdir($sh) or bail("lost a folder", 6);
        my @m = lstat($n) or next;
        next if rename_at(fd_of($sh), $n, fd_of($dh), $n, 1);
        if (unsafe_fs()) { rec("E", "$r\0"); next }
        if ($! + 0 != EEXIST) { rec("E", "$r\0"); next }
        if (!$replace) { rec("C", "$r\0"); next }
        chdir($dh) or bail("lost a folder", 6);
        my @t = lstat($n) or do { rec("C", "$r\0"); next };
        if (S_ISDIR($m[2]) && S_ISDIR($t[2]) && ($depth || 0) < 512) {
            my $cs = open_dir_at($sh, $n) or do { rec("E", "$r\0"); next };
            my $cd = open_dir_at($dh, $n) or do { rec("C", "$r\0"); next };
            place_in($cs, $cd, $r, 1, ($depth || 0) + 1);
            closedir($cs); closedir($cd);
            return if $CANCELLED;
        } elsif (!S_ISDIR($m[2]) && !S_ISDIR($t[2])) {
            rename_at(fd_of($sh), $n, fd_of($dh), $n, 0) or rec("C", "$r\0");
        } else {
            rec("C", "$r\0");
        }
    }
}

# ---- rename one item inside a folder without replacing anything.
sub cmd_rename {
    my $dir = field(); my $old = field(); my $new = field();
    my $D = open_top($dir);
    exit 0 if rename_at(fd_of($D), $old, fd_of($D), $new, 1);
    bail("exists", 17) if $! + 0 == EEXIST;
    bail("unsafe", 22) if unsafe_fs();
    bail("$!", 1);
}

# ---- delete: handle-pinned recursive delete guarded by kernel (dev, ino)
# identity of $HOME and every ancestor up to /. Pre-validates every target
# and descended directory before removing anything (exit 5, zero deletions).
sub protected_home_ids {
    my $home = $ENV{HOME};
    defined $home && $home =~ m{^/} or bail("cannot resolve the home folder", 3);
    opendir(my $cur, $home) or bail("cannot resolve the home folder ($!)", 3);
    fd_of($cur);
    my %prot;
    my @hs = stat($cur) or bail("cannot resolve the home folder ($!)", 3);
    $prot{"$hs[0]:$hs[1]"} = 1;
    if (my @hl = lstat($home)) { $prot{"$hl[0]:$hl[1]"} = 1 }
    for (my $i = 0; $i < 512; $i++) {
        chdir($cur) or bail("cannot resolve the home folder ($!)", 3);
        opendir(my $up, "..") or bail("cannot resolve the home folder ($!)", 3);
        my @us = stat($up) or bail("cannot resolve the home folder ($!)", 3);
        my $k = "$us[0]:$us[1]";
        if ($prot{$k}) { closedir($up); last }
        $prot{$k} = 1;
        closedir($cur);
        $cur = $up;
    }
    closedir($cur);
    if (my @rs = stat("/")) { $prot{"$rs[0]:$rs[1]"} = 1 }
    return %prot;
}

sub scan_protected {
    my ($h, $prot, $path, $depth) = @_;
    bail("$path nested too deeply to delete safely", 1) if ($depth || 0) > 512;
    for my $n (names_in($h)) {
        chdir($h) or bail("lost folder while checking $path", 6);
        my @l = lstat($n) or next;
        if ($prot->{"$l[0]:$l[1]"}) {
            bail("Refusing to delete $path (contains the home folder)", 5);
        }
        if (S_ISDIR($l[2])) {
            my $c = open_dir_at($h, $n) or bail("$path/$n changed while checking", 6);
            my @cs = stat($c) or do { closedir($c); bail("Can't stat $path/$n", 6) };
            if ($prot->{"$cs[0]:$cs[1]"}) {
                closedir($c);
                bail("Refusing to delete $path (contains the home folder)", 5);
            }
            scan_protected($c, $prot, "$path/$n", ($depth || 0) + 1);
            closedir($c);
        }
    }
}

sub remove_at_checked {
    my ($h, $prot, $depth) = @_;
    bail("nested too deeply to delete safely", 1) if ($depth || 0) > 512;
    for my $n (names_in($h)) {
        chdir($h) or bail("lost a folder while deleting", 6);
        my @l = lstat($n) or next;
        if ($prot->{"$l[0]:$l[1]"}) {
            bail("Refusing to delete protected home folder", 5);
        }
        if (S_ISDIR($l[2])) {
            my $c = open_dir_at($h, $n) or bail("folder changed while deleting", 6);
            my @cs = stat($c) or do { closedir($c); bail("Can't stat folder while deleting", 6) };
            if ($prot->{"$cs[0]:$cs[1]"}) {
                closedir($c);
                bail("Refusing to delete protected home folder", 5);
            }
            remove_at_checked($c, $prot, ($depth || 0) + 1);
            closedir($c);
            chdir($h) or bail("lost a folder while deleting", 6);
            my @l2 = lstat($n);
            if (@l2) {
                ($l2[0] == $cs[0] && $l2[1] == $cs[1] && S_ISDIR($l2[2]))
                    or bail("folder changed while deleting", 6);
                rmdir($n) or bail("Can't delete $n: $!", 1);
            }
        } else {
            my @l2 = lstat($n);
            if (@l2) {
                ($l2[0] == $l[0] && $l2[1] == $l[1] && !S_ISDIR($l2[2]))
                    or bail("item changed while deleting", 6);
                unlink($n) or bail("Can't delete $n: $!", 1);
            }
        }
    }
}

sub cmd_delete {
    my $count = field();
    $count =~ /^\d+$/ or bail("bad delete count", 2);
    my @paths = map { field() } 1 .. $count;
    my %prot = protected_home_ids();
    my %parents;
    my @targets;
    for my $raw (@paths) {
        $raw =~ m{^/} or bail("path is not absolute: $raw", 4);
        my $p = $raw;
        $p =~ s{/+$}{};
        $p = "/" if $p eq "";
        bail("Refusing to delete $p", 5) if $p eq "/";
        my ($parent, $name) = $p =~ m{^(.*)/([^/]+)$} or bail("bad path: $raw", 4);
        $parent = "/" if $parent eq "";
        ($name ne '.' && $name ne '..') or bail("Refusing to delete $raw", 5);
        my $ph = $parents{$parent};
        if (!$ph) {
            $ph = open_top($parent);
            $parents{$parent} = $ph;
        }
        chdir($ph) or bail("Can't enter $parent: $!", 3);
        my @l = lstat($name);
        if (!@l) {
            next if $! + 0 == ENOENT;
            bail("Can't inspect $p: $!", 1);
        }
        if ($prot{"$l[0]:$l[1]"}) {
            bail("Refusing to delete $p (matches home folder)", 5);
        }
        if (S_ISDIR($l[2])) {
            my $dh = open_dir_at($ph, $name) or bail("$p changed while checking", 6);
            my @ds = stat($dh) or do { closedir($dh); bail("Can't stat $p", 6) };
            if ($prot{"$ds[0]:$ds[1]"}) {
                closedir($dh);
                bail("Refusing to delete $p (matches home folder)", 5);
            }
            scan_protected($dh, \%prot, $p, 0);
            closedir($dh);
            push @targets, [$ph, $name, $ds[0], $ds[1], 1, $p];
        } else {
            push @targets, [$ph, $name, $l[0], $l[1], 0, $p];
        }
    }
    for my $t (@targets) {
        my ($ph, $name, $dev, $ino, $is_dir, $p) = @$t;
        if ($is_dir) {
            chdir($ph) or bail("lost parent folder for $p", 6);
            my @l = lstat($name);
            if (!@l) {
                next if $! + 0 == ENOENT;
                bail("Can't inspect $p: $!", 1);
            }
            ($l[0] == $dev && $l[1] == $ino && S_ISDIR($l[2]))
                or bail("$p changed during delete", 6);
            my $dh = open_dir_at($ph, $name) or bail("$p changed during delete", 6);
            my @ds = stat($dh) or do { closedir($dh); bail("Can't stat $p", 6) };
            ($ds[0] == $dev && $ds[1] == $ino)
                or do { closedir($dh); bail("$p changed during delete", 6) };
            if ($prot{"$ds[0]:$ds[1]"}) {
                closedir($dh);
                bail("Refusing to delete $p (matches home folder)", 5);
            }
            remove_at_checked($dh, \%prot, 0);
            closedir($dh);
            chdir($ph) or bail("lost parent folder for $p", 6);
            my @l2 = lstat($name);
            if (@l2) {
                ($l2[0] == $dev && $l2[1] == $ino && S_ISDIR($l2[2]))
                    or bail("$p changed during delete", 6);
                rmdir($name) or bail("Can't delete $p: $!", 1);
            }
        } else {
            chdir($ph) or bail("lost parent folder for $p", 6);
            my @l = lstat($name);
            if (@l) {
                ($l[0] == $dev && $l[1] == $ino && !S_ISDIR($l[2]))
                    or bail("$p changed during delete", 6);
                unlink($name) or bail("Can't delete $p: $!", 1);
            }
        }
    }
    closedir($_) for values %parents;
}

my $cmd = field();
if ($cmd eq "send") { cmd_send() } elsif ($cmd eq "recv") { cmd_recv() }
elsif ($cmd eq "rename") { cmd_rename() } elsif ($cmd eq "delete") { cmd_delete() }
else { bail("unknown command", 2) }
exit 0;
