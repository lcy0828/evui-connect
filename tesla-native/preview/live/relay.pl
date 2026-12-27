# relay.pl 本机地址 本机端口 对方 对方端口：把一个端口的连接原样转给另一处，两边都不攒小包
use strict; use IO::Socket::INET; use IO::Select; $SIG{CHLD} = 'IGNORE'; $SIG{PIPE} = 'IGNORE';
my ($bind, $port, $host, $to) = @ARGV;
my $door = IO::Socket::INET->new(LocalAddr => $bind, LocalPort => $port, Listen => 20, ReuseAddr => 1) or die $!;
while (1) {
    my $near = $door->accept or next;
    if (fork) { close $near; next }
    my $far = IO::Socket::INET->new(PeerAddr => $host, PeerPort => $to, Timeout => 5) or exit;
    setsockopt($_, 6, 1, 1) for $near, $far;
    my $both = IO::Select->new($near, $far);
    while (my @ready = $both->can_read) {
        for my $from (@ready) {
            my $into = $from == $near ? $far : $near;
            my $got = sysread($from, my $bytes, 65536); exit unless $got;
            for (my $sent = 0; $sent < $got;) { my $n = syswrite($into, $bytes, $got - $sent, $sent); exit unless defined $n; $sent += $n }
        }
    }
    exit;
}
