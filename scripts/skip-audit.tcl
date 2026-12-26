#!/usr/bin/env tclsh
# skip-audit.tcl — 版別 apidoc/v5.X.patches.json の skip_codegen を一時的に
# 全解除して下流 (libperl-sys) ビルドを実走し、「もう要らなくなった skip」を
# 洗い出す (GH #25 の提案 4)。実走は scripts/multi-perl.tcl --downstream に委譲。
#
# usage: scripts/skip-audit.tcl [flags] VERSION[-MODE] ...
#
#   VERSION        例 5.30。patches ファイルは threaded / non-threaded 共有なので
#                  裸の VERSION は **両モード** を監査する (multi-perl.tcl と違う)
#   VERSION-MODE   5.30-threaded / 5.30-non-threaded で片モードだけ監査
#                  (この場合 --apply は不可)
#
# flags:
#   -n                 計画 (候補と leg) を表示するだけで実走しない
#   --all              skip_codegen を持つ全 apidoc/v5.*.patches.json を対象に
#   --only-auto        reason に "(auto-generated)" を含む skip だけを候補に
#   --names A,B,...    候補をこの名前だけに絞る
#   --max-rounds N     1 leg あたりの最大ビルド回数 (既定 8)
#   --apply            全 leg で不要と確定した skip を patches ファイルから削除する
#                      (EXPOSED が 1 件でもある版・完走しなかった版は書き換えない)
#   --restore          中断された前回実行のバックアップから patches を復元して終了
#   --libperl-rs DIR / --branch BR / --use-debian-archive / --no-debian-archive
#                      multi-perl.tcl へそのまま渡す
#
# 手順 (leg ごと):
#   1. 候補 skip を全部外した patches を書き、キャッシュを消して下流ビルド
#   2. 失敗したら build-error.log の primary span を macro_bindings.rs の関数に
#      対応付け、失敗した関数だけ一時 skip として戻して再ビルド
#   3. ビルドが通るまで繰り返す (rustc は名前解決エラーがあると型検査まで
#      進まないので、エラーは複数ラウンドに分かれて出る)
#
# 分類:
#   STALE         候補のうち、外しても全 leg でビルドが通ったもの (削除可)
#   STILL NEEDED  候補のうち、外すとその関数自身がコンパイルエラーになるもの
#                 (最初のエラーを併記 — "(auto-generated)" な reason の書き換え材料)
#   EXPOSED       候補ではないのに、skip を外した結果エラーになった関数
#                 (cascade で隠れていたもの等)。CLAUDE.md の skip_codegen 運用
#                 ポリシーに従い、原因分類は人が行う — 自動では skip に足さない
#
# 作業中は apidoc/v5.X.patches.json を書き換える。元の内容は
# tmp/skip-audit/backup/ に退避し、終了時 (エラー時含む) に必ず書き戻す。
# Ctrl-C 等で書き戻せなかった場合は `scripts/skip-audit.tcl --restore`。
#
# exit: 0 = stale 無し (または --apply 成功) / 1 = stale あり・未完走あり / 2 = usage
#
# --apply 後は APIDOC_DATA_VERSION (src/apidoc_data.rs) の bump を忘れずに。

package require Tcl 8.6-
package require json

set repoDir [file dirname [file dirname [file normalize [info script]]]]
set stateDir [file join $repoDir tmp multi-perl]
set auditDir [file join $repoDir tmp skip-audit]
set backupDir [file join $auditDir backup]

#========================================
# ファイル I/O (Tcl 9 の readFile/writeFile と衝突しない名前にする)

proc slurp {path} {
    set fh [open $path r]
    fconfigure $fh -encoding utf-8
    set data [read $fh]
    close $fh
    return $data
}

proc spit {path data} {
    set fh [open $path w]
    fconfigure $fh -encoding utf-8
    puts -nonewline $fh $data
    close $fh
}

proc patchesPath {ver} {
    file join $::repoDir apidoc v$ver.patches.json
}

#========================================
# patches.json の分解と再構成
#
# reason 等の自由記述を壊さないよう、JSON 全体を dict にして書き戻すことは
# しない。"patches" 配列の要素 (top-level object) の文字範囲だけを文字列・
# エスケープを意識したスキャンで切り出し、要素単位で残す/落とす/足す。
#
# 戻り値: dict {prefix tail indent elems}
#   prefix = 先頭〜 "patches": [ まで / tail = 最終要素の後〜末尾
#   elems  = {text name kind reason} のリスト

proc scanPatches {text} {
    if {![regexp -indices {"patches"\s*:\s*\[} $text m]} {
        error "no \"patches\" array found"
    }
    set open [lindex $m 1]
    set n [string length $text]
    set depth 0
    set inStr 0
    set esc 0
    set start -1
    set lastEnd $open
    set firstStart -1
    set elems {}
    set closed 0
    for {set i [expr {$open + 1}]} {$i < $n} {incr i} {
        set c [string index $text $i]
        if {$inStr} {
            if {$esc} {
                set esc 0
            } elseif {$c eq "\\"} {
                set esc 1
            } elseif {$c eq "\""} {
                set inStr 0
            }
            continue
        }
        if {$c eq "\""} {
            set inStr 1
        } elseif {$c eq "\{" || $c eq "\["} {
            if {$depth == 0} {
                if {$c ne "\{"} { error "patches element is not an object (offset $i)" }
                set start $i
                if {$firstStart < 0} { set firstStart $i }
            }
            incr depth
        } elseif {$c eq "\}" || $c eq "\]"} {
            if {$depth == 0} { set closed 1; break }
            incr depth -1
            if {$depth == 0} {
                set etext [string range $text $start $i]
                set d [::json::json2dict $etext]
                set reason [expr {[dict exists $d reason] ? [dict get $d reason] : ""}]
                lappend elems [dict create text $etext \
                    name [dict get $d name] kind [dict get $d kind] reason $reason]
                set lastEnd $i
            }
        }
    }
    if {!$closed} { error "unterminated \"patches\" array" }

    set indent "    "
    if {$firstStart >= 0} {
        set lead [string range $text [expr {$open + 1}] [expr {$firstStart - 1}]]
        set nl [string last "\n" $lead]
        if {$nl >= 0} { set indent [string range $lead [expr {$nl + 1}] end] }
    }
    dict create \
        prefix [string range $text 0 $open] \
        tail [string range $text [expr {$lastEnd + 1}] end] \
        indent $indent \
        elems $elems
}

proc renderPatches {parsed elemTexts} {
    set out [dict get $parsed prefix]
    if {[llength $elemTexts]} {
        set indent [dict get $parsed indent]
        append out "\n" [join [lmap t $elemTexts { string cat $indent $t }] ",\n"]
    }
    append out [dict get $parsed tail]
    # 壊れた JSON を apidoc/ に置かないための検算
    ::json::json2dict $out
    return $out
}

proc tempSkipElem {name round} {
    format {{ "name": "%s", "kind": "skip_codegen", "reason": "skip-audit: temporary re-skip (failed in round %d)" }} \
        $name $round
}

#========================================
# build-error.log → 失敗関数
#
# tools/build-error-to-vpatches.pl と同じ規則: error ヘッダ直後の primary span
# だけを拾い、note/help が指す span (呼ばれた側) は除外する。
#
# 戻り値: dict {lines {行番号 → 最初の error ヘッダ} other {macro_bindings.rs 以外を指す error}}

proc parseBuildErrors {logPath} {
    set lines [dict create]
    set other {}
    if {![file exists $logPath]} { return [dict create lines $lines other $other] }
    set inPrimary 0
    set cur ""
    foreach line [split [slurp $logPath] "\n"] {
        set line [string trimright $line "\r"]
        regsub -all {\x1b\[[0-9;]*m} $line {} line
        if {[regexp {^error(?:\[E\d+\])?: } $line]} {
            set inPrimary 1
            set cur $line
        } elseif {[regexp {^(?:warning|note|help)(?:\[.*?\])?: } $line]} {
            set inPrimary 0
        }
        if {!$inPrimary} continue
        if {[regexp -- {--> \S*/macro_bindings\.rs:(\d+):\d+} $line -> ln]} {
            if {![dict exists $lines $ln]} { dict set lines $ln $cur }
        } elseif {[regexp -- {--> (\S+:\d+):\d+} $line -> loc]} {
            lappend other "$cur  @ $loc"
        }
    }
    dict create lines $lines other $other
}

# macro_bindings.rs を走査して {generated {関数名...} failed {関数名 → error ヘッダ}} を返す
proc scanBindings {bindingsPath errLines} {
    set generated [dict create]
    set failed [dict create]
    if {![file exists $bindingsPath]} {
        return [dict create generated $generated failed $failed]
    }
    set cur ""
    set ln 0
    foreach line [split [slurp $bindingsPath] "\n"] {
        incr ln
        if {[regexp {^\s*pub(?:\s+unsafe)?\s+fn\s+([A-Za-z_][A-Za-z0-9_]*)\s*[(<]} $line -> fn]} {
            set cur $fn
            dict set generated $fn 1
        }
        if {$cur ne "" && [dict exists $errLines $ln] && ![dict exists $failed $cur]} {
            dict set failed $cur [dict get $errLines $ln]
        }
    }
    dict create generated $generated failed $failed
}

#========================================
# 1 leg の実走

proc clearLegCaches {leg} {
    global stateDir
    set outLeg [file join $stateDir out $leg]
    # apidoc 展開キャッシュの key は APIDOC_DATA_VERSION だけなので毎回消す。
    # libperl-sys の build dir も消さないと build.rs が再実行されない
    # (doc/multi-perl-testing.md「apidoc/ 編集の反復時」)
    file delete -force [file join $outLeg apidoc-cache]
    foreach d [glob -nocomplain -directory \
                   [file join $stateDir target-downstream $leg debug build] libperl-sys-*] {
        file delete -force $d
    }
    # 前ラウンドの成果物を誤って読まないように
    file delete -force [file join $outLeg macro_bindings.rs] [file join $outLeg build-error.log]
}

# multi-perl.tcl --downstream を 1 leg 実行し、summary 行の downstream 状態を返す
proc runDownstream {leg logPath} {
    global repoDir opt
    set cmd [list [info nameofexecutable] [file join $repoDir scripts multi-perl.tcl] \
                 --downstream {*}$opt(passthru) $leg]
    puts "# $cmd  (log: $logPath)"
    # stdin を /dev/null にして podman の -it を抑止 (ログに制御文字を入れない)
    catch {
        exec sh -c {"$@" 2>&1 | tee "$0"} $logPath {*}$cmd </dev/null >@stdout 2>@stderr
    }
    set status "NG (no summary line)"
    if {[file exists $logPath]} {
        set re [format {(?n)^\s*%s\s+smoke=\S+ downstream=(\S+)} [string map {. \\. - \\-} $leg]]
        if {[regexp -- $re [slurp $logPath] -> ds]} { set status $ds }
    }
    return $status
}

# 戻り値: dict {status ok|stuck|max-rounds, rounds N, failed {関数名 → error ヘッダ},
#               generated {関数名 → 1}, other {...}, lastLog path}
proc auditLeg {ver leg parsed keepTexts} {
    global opt stateDir auditDir
    set legDir [file join $auditDir $leg]
    file mkdir $legDir
    set outLeg [file join $stateDir out $leg]

    set failed [dict create]
    set failedRound [dict create]
    set generated [dict create]
    set other {}
    set status max-rounds
    set log ""
    for {set round 1} {$round <= $opt(max-rounds)} {incr round} {
        puts "\n===== skip-audit: $leg round $round ([dict size $failed] re-skipped) ====="
        set texts $keepTexts
        dict for {name r} $failedRound { lappend texts [tempSkipElem $name $r] }
        spit [patchesPath $ver] [renderPatches $parsed $texts]

        clearLegCaches $leg
        set log [file join $legDir round-$round.log]
        set ds [runDownstream $leg $log]

        set errLog [file join $outLeg build-error.log]
        if {[file exists $errLog]} {
            file copy -force $errLog [file join $legDir round-$round.build-error.log]
        }
        set errs [parseBuildErrors $errLog]
        set scan [scanBindings [file join $outLeg macro_bindings.rs] [dict get $errs lines]]
        set generated [dict get $scan generated]
        set other [dict get $errs other]

        if {$ds eq "OK"} { set status ok; break }

        set new 0
        dict for {name msg} [dict get $scan failed] {
            if {[dict exists $failed $name]} continue
            dict set failed $name $msg
            dict set failedRound $name $round
            incr new
        }
        puts "== skip-audit: $leg round $round: downstream=$ds, $new new failing function(s) =="
        if {$new == 0} {
            # 関数に帰着できない失敗 (apt/ネットワーク、macro_bindings.rs の外の
            # エラー、既に re-skip 済みの関数の再失敗)。これ以上は進めない
            set status stuck
            break
        }
    }
    dict create status $status rounds [expr {min($round, $opt(max-rounds))}] \
        failed $failed generated $generated other $other lastLog $log
}

#========================================
# 1 版の監査とレポート

proc modeAbbrev {leg} {
    expr {[string match *-non-threaded $leg] ? "nt" : "th"}
}

# 戻り値: {stale 件数, 完走したか, 書き換えたか}
proc auditVersion {ver legs} {
    global opt backupDir auditDir
    set path [patchesPath $ver]
    set rel apidoc/[file tail $path]
    if {![file exists $path]} {
        puts "== skip-audit: perl $ver: $rel が無い (版別 skip 無し) — skip =="
        return {0 1 0}
    }
    set orig [slurp $path]
    set parsed [scanPatches $orig]

    set candidates {}
    set keepTexts {}
    foreach e [dict get $parsed elems] {
        set isCand [expr {[dict get $e kind] eq "skip_codegen"}]
        if {$isCand && $opt(only-auto) && ![string match "*(auto-generated)*" [dict get $e reason]]} {
            set isCand 0
        }
        if {$isCand && [llength $opt(names)] && [dict get $e name] ni $opt(names)} {
            set isCand 0
        }
        if {$isCand} {
            lappend candidates [dict get $e name]
        } else {
            lappend keepTexts [dict get $e text]
        }
    }

    puts "== skip-audit: perl $ver: [llength $candidates] candidate skip(s) in $rel, legs: $legs =="
    if {$opt(dryrun)} {
        foreach name $candidates { puts "   $name" }
        return {0 1 0}
    }
    if {![llength $candidates]} { return {0 1 0} }

    set backup [file join $backupDir [file tail $path]]
    if {[file exists $backup]} {
        error "$backup が残っている (前回実行が中断された?)。\
先に scripts/skip-audit.tcl --restore を実行すること"
    }
    file mkdir $backupDir
    spit $backup $orig

    set results [dict create]
    try {
        foreach leg $legs {
            dict set results $leg [auditLeg $ver $leg $parsed $keepTexts]
        }
    } finally {
        spit $path $orig
        file delete $backup
    }

    # ---- 分類 ----
    set complete 1
    set needed [dict create]   ;# name → {leg msg ...}
    set exposed [dict create]
    dict for {leg r} $results {
        if {[dict get $r status] ne "ok"} { set complete 0 }
        dict for {name msg} [dict get $r failed] {
            if {$name in $candidates} {
                dict lappend needed $name $leg $msg
            } else {
                dict lappend exposed $name $leg $msg
            }
        }
    }
    set stale [lmap name $candidates {
        if {[dict exists $needed $name]} continue
        set name
    }]

    # ---- レポート ----
    set rep {}
    lappend rep "===== skip-audit report: perl $ver ($rel) ====="
    lappend rep "candidates: [llength $candidates]"
    dict for {leg r} $results {
        lappend rep [format "  %-20s %s (%d round(s))" $leg [dict get $r status] [dict get $r rounds]]
    }
    if {!$complete} {
        lappend rep ""
        lappend rep "!! 完走していない leg がある — 下の STALE は未確定 (参考値) !!"
        dict for {leg r} $results {
            if {[dict get $r status] eq "ok"} continue
            lappend rep "  $leg: [dict get $r status]  log: [dict get $r lastLog]"
            foreach o [lrange [dict get $r other] 0 9] { lappend rep "    $o" }
        }
    }
    lappend rep ""
    lappend rep "STALE — skip を外しても全 leg でビルドが通る: [llength $stale]"
    foreach name $stale {
        set marks {}
        dict for {leg r} $results {
            set g [expr {[dict exists [dict get $r generated] $name] ? "generated" : "not-generated"}]
            lappend marks "[modeAbbrev $leg]=$g"
        }
        lappend rep [format "  %-32s %s" $name [join $marks " "]]
    }
    lappend rep ""
    lappend rep "STILL NEEDED — 外すとその関数がコンパイルエラー: [dict size $needed]"
    dict for {name hits} $needed {
        foreach {leg msg} $hits {
            lappend rep [format "  %-32s %s  %s" $name [modeAbbrev $leg] $msg]
        }
    }
    lappend rep ""
    lappend rep "EXPOSED — 候補外だが skip 解除で失敗が露出 (要・原因分類): [dict size $exposed]"
    dict for {name hits} $exposed {
        foreach {leg msg} $hits {
            lappend rep [format "  %-32s %s  %s" $name [modeAbbrev $leg] $msg]
        }
    }

    # ---- --apply ----
    set applied 0
    if {$opt(apply) && [llength $stale]} {
        lappend rep ""
        set modes [lsort [lmap leg $legs { modeAbbrev $leg }]]
        if {!$complete} {
            lappend rep "--apply: 見送り (未完走の leg がある)"
        } elseif {$modes ne {nt th}} {
            lappend rep "--apply: 見送り (両モードを監査していない)"
        } elseif {[dict size $exposed]} {
            lappend rep "--apply: 見送り (EXPOSED がある — 先に原因を分類すること)"
        } else {
            set texts [lmap e [dict get $parsed elems] {
                if {[dict get $e kind] eq "skip_codegen" && [dict get $e name] in $stale} continue
                dict get $e text
            }]
            spit $path [renderPatches $parsed $texts]
            set applied 1
            lappend rep "--apply: $rel から [llength $stale] 件を削除した"
        }
    }

    set text [join $rep "\n"]
    puts "\n$text\n"
    file mkdir $auditDir
    spit [file join $auditDir report-$ver.txt] "$text\n"
    list [llength $stale] $complete $applied
}

#========================================
# main

proc usage {{rc 2}} {
    puts stderr "usage: scripts/skip-audit.tcl \[flags] VERSION\[-MODE] ...\
 (詳細はスクリプト冒頭コメント)"
    exit $rc
}

proc main {argv} {
    global opt repoDir backupDir
    cd $repoDir
    array set opt {
        dryrun 0 all 0 only-auto 0 apply 0 restore 0
        names {} max-rounds 8 passthru {}
    }
    set specs {}
    for {set i 0} {$i < [llength $argv]} {incr i} {
        set a [lindex $argv $i]
        switch -- $a {
            -n { set opt(dryrun) 1 }
            --all - --only-auto - --apply - --restore {
                set opt([string range $a 2 end]) 1
            }
            --names - --max-rounds - --libperl-rs - --branch {
                incr i
                if {$i >= [llength $argv]} { puts stderr "$a needs a value"; exit 2 }
                set v [lindex $argv $i]
                switch -- $a {
                    --names { set opt(names) [split $v ,] }
                    --max-rounds { set opt(max-rounds) $v }
                    default { lappend opt(passthru) $a $v }
                }
            }
            --use-debian-archive - --no-debian-archive { lappend opt(passthru) $a }
            --help - -h { usage 0 }
            default {
                if {[string match -* $a]} { puts stderr "unknown option: $a"; exit 2 }
                lappend specs $a
            }
        }
    }
    if {![string is integer -strict $opt(max-rounds)] || $opt(max-rounds) < 1} {
        puts stderr "--max-rounds needs a positive integer"; exit 2
    }

    if {$opt(restore)} {
        set backups [glob -nocomplain -directory $backupDir v*.patches.json]
        if {![llength $backups]} { puts "no backup to restore"; exit 0 }
        foreach b $backups {
            set dest [file join $repoDir apidoc [file tail $b]]
            puts "restore: $dest"
            file copy -force $b $dest
            file delete $b
        }
        exit 0
    }

    # 版 → leg リスト (指定順を保つ)
    set legsOf [dict create]
    if {$opt(all)} {
        foreach p [lsort -dictionary [glob -nocomplain -directory \
                                          [file join $repoDir apidoc] v5.*.patches.json]] {
            regexp {v(5\.\d+)\.patches\.json$} $p -> ver
            lappend specs $ver
        }
    }
    if {![llength $specs]} usage
    foreach spec $specs {
        if {[regexp {^(\d+\.\d+)-(threaded|non-threaded)$} $spec -> ver mode]} {
            set add [list $ver-$mode]
        } elseif {[regexp {^\d+\.\d+$} $spec]} {
            set ver $spec
            set add [list $ver-non-threaded $ver-threaded]
        } else {
            puts stderr "cannot parse version spec: $spec (expected X.Y\[-threaded|-non-threaded])"
            exit 2
        }
        if {![dict exists $legsOf $ver]} { dict set legsOf $ver {} }
        foreach leg $add {
            if {$leg ni [dict get $legsOf $ver]} { dict lappend legsOf $ver $leg }
        }
    }

    set rc 0
    set summary {}
    dict for {ver legs} $legsOf {
        lassign [auditVersion $ver $legs] nStale complete applied
        if {!$complete || ($nStale > 0 && !$applied)} { set rc 1 }
        lappend summary [format "  %-6s stale=%-3d %s%s" $ver $nStale \
                             [expr {$complete ? "complete" : "INCOMPLETE"}] \
                             [expr {$applied ? " (applied)" : ""}]]
    }
    if {!$opt(dryrun)} {
        puts "===== skip-audit summary ====="
        puts [join $summary "\n"]
        puts "reports: tmp/skip-audit/report-<ver>.txt   logs: tmp/skip-audit/<leg>/"
        if {[string match "*(applied)*" [join $summary]]} {
            puts "NOTE: apidoc/ を書き換えた。src/apidoc_data.rs の APIDOC_DATA_VERSION を bump すること"
        }
    }
    exit $rc
}

if {[info exists argv0] && [file normalize $argv0] eq [file normalize [info script]]} {
    main $argv
}
