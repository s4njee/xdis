#!/bin/bash
# Sets up an Arch Linux WSL2 distro as an xdis worker that matches apollo (docs/hosts.md, `windows`;
# plan-windows.md). Run as root inside the distro:
#
#   wsl.exe -d archlinux -u root -- bash /mnt/c/Users/<you>/xdis-setup/setup-wsl-arch.sh
#
# with this box's libavif package, xs-rs and public key copied into that folder first (`tar` through
# ssh: scp and sftp to a Windows OpenSSH server whose shell is bash.exe hang). Idempotent.
set -euxo pipefail
src=${XDIS_SETUP_SRC:-$(dirname "$(readlink -f "$0")")}
user=${XDIS_SETUP_USER:-sanjee}
# About 80% of the machine, as the user asked on 2026-12-08, counting what Windows spends running the
# VM and relaying its traffic: 22 of 32 threads kept Windows' total CPU at 75-79% with every slot
# encoding. 1200% kept it under half (42-45%). See docs/hosts.md.
quota=${XDIS_SETUP_CPU_QUOTA:-2200%}

# W2.1: the Arch Linux Archive snapshot apollo uses, for every package.
echo 'Server = https://archive.archlinux.org/repos/2026/10/22/$repo/os/$arch' > /etc/pacman.d/mirrorlist
pacman -Sy --noconfirm archlinux-keyring
pacman -Su --noconfirm
pacman -S --needed --noconfirm libavif imagemagick ghostscript fd openssh sudo

# W2.2: this box's CachyOS libavif build (signature checked on the coordinator).
cp "$src/libavif-1.4.2-1.1-x86_64_v4.pkg.tar.zst" /tmp/
pacman -U --noconfirm --arch x86_64_v4 /tmp/libavif-1.4.2-1.1-x86_64_v4.pkg.tar.zst
rm /tmp/libavif-1.4.2-1.1-x86_64_v4.pkg.tar.zst

# W2.4: an update must not replace the encoders.
grep -q '^IgnorePkg *= *libavif' /etc/pacman.conf ||
    sed -i 's/^#\?IgnorePkg *=.*/IgnorePkg = libavif aom imagemagick ghostscript/' /etc/pacman.conf

# W3.2: sshd on 2223 inside WSL (Ubuntu's sshd has 2222), keys only. The coordinator reaches it
# with `ssh -W 127.0.0.1:2223` through the Windows OpenSSH server (docs/hosts.md).
mkdir -p /etc/ssh/sshd_config.d
grep -q '^Include /etc/ssh/sshd_config.d' /etc/ssh/sshd_config ||
    sed -i '1i Include /etc/ssh/sshd_config.d/*.conf' /etc/ssh/sshd_config
cat > /etc/ssh/sshd_config.d/xdis.conf <<'EOF'
Port 2223
PasswordAuthentication no
KbdInteractiveAuthentication no
EOF
ssh-keygen -A
/usr/sbin/sshd -t
systemctl enable sshd
systemctl restart sshd

# The keeper scripts/wsl-proxy.sh starts through wsl.exe for each connection. WSL stops a distro about
# 15 s after its last wsl.exe process ends, open ssh connections or not, so this one starts sshd,
# prints the distro's address, and then stays while any connection to sshd lasts. It ends by itself,
# so it can't outlive the connections even if Windows never passes the close on.
cat > /usr/local/bin/xdis-wsl-keeper <<'EOF'
#!/bin/sh
port=${1:-2223}
systemctl start sshd
ip -4 -o addr show eth0
sleep 30
while ss -Htn state established "( sport = :$port )" | grep -q .; do sleep 15; done
EOF
chmod 755 /usr/local/bin/xdis-wsl-keeper

# The user's key and the pinned xs-rs.
id "$user"
home=$(getent passwd "$user" | cut -d: -f6)
install -d -m700 -o "$user" -g "$user" "$home/.ssh" "$home/.local" "$home/.local/bin"
install -m600 -o "$user" -g "$user" "$src/id_ed25519.pub" "$home/.ssh/authorized_keys"
install -m755 -o "$user" -g "$user" "$src/xs-rs" "$home/.local/bin/xs-rs"

# The cap: everything the user runs here (ssh sessions included) shares $quota of CPU time. Memory is
# capped below the VM's 15 GiB, which another distro may share.
uid=$(id -u "$user")
mkdir -p "/etc/systemd/system/user-$uid.slice.d"
cat > "/etc/systemd/system/user-$uid.slice.d/50-xdis.conf" <<EOF
[Slice]
CPUQuota=$quota
MemoryHigh=10G
MemoryMax=12G
EOF
systemctl daemon-reload

# Report.
pacman -Q libavif aom imagemagick ghostscript fd openssh glibc libyuv dav1d
avifenc --version | head -3
systemctl show "user-$uid.slice" -p CPUQuotaPerSecUSec -p MemoryHigh -p MemoryMax
echo SETUP-DONE
