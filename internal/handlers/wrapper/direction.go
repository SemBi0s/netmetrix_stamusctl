package wrapper

import (
	// Common

	"strconv"

	// External
	"github.com/spf13/cobra"

	// Internal
	"stamus-ctl/internal/app"
	compose "stamus-ctl/internal/docker-compose"
	"stamus-ctl/pkg/mocker"
)

func HandleUp(conf string, removeOrphans bool) error {
	if !app.IsCtl() {
		conf = app.GetConfigsFolder(conf)
	}
	if app.Mode.IsTest() {
		return mocker.Mocked.Up(conf)
	}
	return handleUp(conf, removeOrphans)
}

// HandleUp handles the up command, similar to the up command in docker-compose
func handleUp(configName string, removeOrphans bool) error {
	// Get command
	command := compose.GetComposeCmd("up")
	// Set flags
	command.Flags().Lookup("config").DefValue = configName
	command.Flags().Lookup("config").Value.Set(configName)
	command.Flags().Lookup("detach").DefValue = "true"
	command.Flags().Lookup("detach").Value.Set("true")
	// Remove orphans by default: the rendered compose file is the source of truth,
	// so containers no longer in it (e.g. after `config set arkime=false`) must go.
	// Use Flags().Set so the value is marked as explicitly set and the wrapper's
	// default-on logic does not override an opt-out.
	if err := command.Flags().Set("remove-orphans", strconv.FormatBool(removeOrphans)); err != nil {
		return err
	}
	// Create root command
	var cmd *cobra.Command = &cobra.Command{Use: "compose"}
	cmd.SetArgs([]string{"up"})
	cmd.AddCommand(command)
	// Run command
	return cmd.Execute()
}

func HandleDown(conf string, removeOrphans bool, volumes bool) error {
	if !app.IsCtl() {
		conf = app.GetConfigsFolder(conf)
	}
	if app.Mode.IsTest() {
		return mocker.Mocked.Down(conf)
	}
	return handleDown(conf, removeOrphans, volumes)
}

// HandleDown handles the down command, similar to the down command in docker-compose
func handleDown(configName string, removeOrphans bool, volumes bool) error {
	command, err := downCommand(configName, removeOrphans, volumes)
	if err != nil {
		return err
	}
	// Create root command
	var cmd *cobra.Command = &cobra.Command{Use: "compose"}
	cmd.SetArgs([]string{"down"})
	cmd.AddCommand(command)
	// Run command
	return cmd.Execute()
}

// downCommand returns the down command with its flags set
func downCommand(configName string, removeOrphans bool, volumes bool) (*cobra.Command, error) {
	// Get command
	command := compose.GetComposeCmd("down")
	// Set flags
	command.Flags().Lookup("config").DefValue = configName
	command.Flags().Lookup("config").Value.Set(configName)
	// Use Flags().Set so the value is marked as explicitly set: otherwise the
	// PreRunE of compose replaces it by COMPOSE_REMOVE_ORPHANS.
	if err := command.Flags().Set("remove-orphans", strconv.FormatBool(removeOrphans)); err != nil {
		return nil, err
	}
	command.Flags().Lookup("volumes").DefValue = strconv.FormatBool(volumes)
	command.Flags().Lookup("volumes").Value.Set(strconv.FormatBool(volumes))
	return command, nil
}
