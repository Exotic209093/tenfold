#!/usr/bin/perl
# Which zlib parameters reproduce the zlib streams embedded in files, bit for bit.
#
# Usage: perl tools/zlib-exact.pl <root> <list.tsv>   (list = path<TAB>size lines)
#
# Finds `[count:u32][inflated:u32][compressed:u32][zlib stream]` records with
# count = compressed + 8 (UE4 `FReflectionCaptureFullHDRDerivedData`), inflates each,
# re-deflates it with Compress::Raw::Zlib (Git for Windows' Perl bundles madler zlib
# 1.2.13; check `zlib_version` and `is_zlibng` below) at every level and memLevel 8/9,
# and reports how many streams and bytes each parameter set reproduces exactly, plus
# the single-thread inflate and level-6 deflate speed. Read-only.
use strict;
use warnings;
use Compress::Raw::Zlib;
use Time::HiRes qw(time);

my ($root, $list) = @ARGV;
die "usage: zlib-exact.pl <root> <list.tsv>\n" unless defined $list;
printf "zlib %s (%s)\n", Compress::Raw::Zlib::zlib_version(),
  Compress::Raw::Zlib::is_zlibng() ? 'zlib-ng' : 'madler';

sub deflate_with {
    my ($raw, $level, $mem) = @_;
    my ($d) = Compress::Raw::Zlib::Deflate->new(
        -Level => $level, -MemLevel => $mem, -WindowBits => 15, -Bufsize => 1 << 21);
    my ($a, $b) = ('', '');
    $d->deflate($raw, $a);
    $d->flush($b);
    return $a . $b;
}

open(my $lf, '<', $list) or die "$list: $!";
my (%hits, %hit_bytes);
my ($n, $bytes, $raw_bytes, $t_inf, $t_def) = (0, 0, 0, 0, 0);
while (my $line = <$lf>) {
    chomp $line;
    my ($rel) = split /\t/, $line;
    next unless defined $rel && length $rel;
    open(my $fh, '<:raw', "$root/$rel") or die "$rel: $!";
    my $data = do { local $/; <$fh> };
    close $fh;
    while ($data =~ /\x78[\x01\x5e\x9c\xda]/g) {
        my $i = pos($data) - 2 - 12;
        next if $i < 0;
        my ($count, $u, $c) = unpack('VVV', substr($data, $i, 12));
        next if $count != $c + 8 || $u > (64 << 20) || $c < 3 || $i + 12 + $c > length($data);
        my $z = substr($data, $i + 12, $c);
        my $t0 = time;
        my ($inf) = Compress::Raw::Zlib::Inflate->new(-ConsumeInput => 0, -LimitOutput => 0);
        my $raw;
        my $st = $inf->inflate($z, $raw);
        next unless $st == Z_STREAM_END && length($raw) == $u;
        $t_inf += time - $t0;
        $t0 = time;
        my $l6 = deflate_with($raw, 6, 8);
        $t_def += time - $t0;
        my $match;
        if ($l6 eq $z) {
            $match = 'level 6 memLevel 8';
        } else {
            OUTER: for my $level (1 .. 9) {
                for my $mem (8, 9) {
                    if (deflate_with($raw, $level, $mem) eq $z) {
                        $match = "level $level memLevel $mem";
                        last OUTER;
                    }
                }
            }
        }
        $match //= 'none';
        $hits{$match}++;
        $hit_bytes{$match} += $c;
        $n++;
        $bytes += $c;
        $raw_bytes += $u;
        pos($data) = $i + 12 + $c;
    }
}
printf "%d streams, %d bytes (%d inflated)\n", $n, $bytes, $raw_bytes;
printf "  %-22s %6d streams %12d bytes\n", $_, $hits{$_}, $hit_bytes{$_} for sort keys %hits;
printf "inflate %.0f MB/s, level-6 deflate %.1f MB/s (inflated bytes, one thread)\n",
  $raw_bytes / 1e6 / ($t_inf || 1e-9), $raw_bytes / 1e6 / ($t_def || 1e-9) if $n;
