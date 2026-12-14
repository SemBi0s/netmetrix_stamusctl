package compose

import (
	"os"
	"testing"

	"github.com/docker/cli/cli/command"
	commands "github.com/docker/compose/v5/cmd/compose"
	"github.com/docker/compose/v5/cmd/display"
	"github.com/spf13/cobra"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

// Compose renamed exec --no-TTY to --no-tty: both must work.
func TestExecKeepsNoTTYAlias(t *testing.T) {
	for _, flag := range []string{"--no-TTY=false", "--no-tty=false"} {
		cmd := GetComposeCmd("exec")
		require.NoError(t, cmd.ParseFlags([]string{flag}))
		assert.Equal(t, "false", cmd.Flags().Lookup("no-tty").Value.String())
	}
}

// Compose v5 accepts --volume for --volumes, which deletes data: down must keep
// refusing it.
func TestDownRefusesVolumeAlias(t *testing.T) {
	cmd := GetComposeCmd("down")
	assert.ErrorContains(t, cmd.ParseFlags([]string{"--volume"}), "unknown flag: --volume")
	assert.Equal(t, "false", cmd.Flags().Lookup("volumes").Value.String())
	require.NoError(t, cmd.ParseFlags([]string{"--volumes"}))
	assert.Equal(t, "true", cmd.Flags().Lookup("volumes").Value.String())
}

// Every flag listed in ComposeFlags must still exist in Compose, except
// exec --dry-run and logs --details, which its commands never had.
func TestComposeFlagsExist(t *testing.T) {
	_, cmds := WrappedCmd(ComposeFlags)
	for name, flags := range ComposeFlags {
		require.Contains(t, cmds, name)
		for _, flag := range append(flags.Root, flags.Leaf...) {
			if flag == "dry-run" || flag == "details" {
				continue
			}
			assert.NotNil(t, cmds[name].Flags().Lookup(flag), "%s --%s", name, flag)
		}
	}
}

func TestSetDisplay(t *testing.T) {
	dockerCli, err := command.NewDockerCli()
	require.NoError(t, err)

	mode := display.Mode
	defer func() { display.Mode = mode }()

	run := func() *commands.BackendOptions {
		display.Mode = display.ModeAuto
		options := &commands.BackendOptions{}
		ran := false
		cmd := &cobra.Command{RunE: func(*cobra.Command, []string) error {
			ran = true
			return nil
		}}
		setDisplay(cmd, dockerCli, options)
		require.NoError(t, cmd.RunE(cmd, nil))
		assert.True(t, ran)
		if dockerCli.Err().IsTerminal() {
			assert.Equal(t, display.ModeTTY, display.Mode)
		} else {
			assert.Equal(t, display.ModePlain, display.Mode)
		}
		return options
	}

	t.Run("menu is off by default", func(t *testing.T) {
		t.Setenv(commands.ComposeMenu, "") // restores the variable at the end
		os.Unsetenv(commands.ComposeMenu)
		options := run()
		assert.Len(t, options.Options, 1, "an event processor is set")
		assert.Equal(t, "false", os.Getenv(commands.ComposeMenu))
	})
	t.Run("menu can be enabled", func(t *testing.T) {
		t.Setenv(commands.ComposeMenu, "true")
		run()
		assert.Equal(t, "true", os.Getenv(commands.ComposeMenu))
	})
}
