// Single-device kubelet plugin for a disposable CDI acceptance node.
package main

import (
	"context"
	"fmt"
	"google.golang.org/grpc"
	"google.golang.org/grpc/credentials/insecure"
	api "k8s.io/kubelet/pkg/apis/deviceplugin/v1beta1"
	"log"
	"net"
	"time"
)

const endpoint = "nt17-test.sock"

type plugin struct {
	api.UnimplementedDevicePluginServer
}

func (plugin) GetDevicePluginOptions(context.Context, *api.Empty) (*api.DevicePluginOptions, error) {
	return &api.DevicePluginOptions{}, nil
}

func (plugin) ListAndWatch(_ *api.Empty, stream grpc.ServerStreamingServer[api.ListAndWatchResponse]) error {
	if err := stream.Send(&api.ListAndWatchResponse{Devices: []*api.Device{{ID: "fuse", Health: api.Healthy}}}); err != nil {
		return err
	}
	<-stream.Context().Done()
	return nil
}

func (plugin) Allocate(_ context.Context, r *api.AllocateRequest) (*api.AllocateResponse, error) {
	if len(r.ContainerRequests) != 1 || len(r.ContainerRequests[0].DevicesIds) != 1 || r.ContainerRequests[0].DevicesIds[0] != "fuse" {
		return nil, fmt.Errorf("unexpected allocation")
	}
	log.Print("allocated fuse")
	return &api.AllocateResponse{ContainerResponses: []*api.ContainerAllocateResponse{{CdiDevices: []*api.CDIDevice{{Name: "lab.example/accel=fuse"}}}}}, nil
}

func main() {
	listener, err := net.Listen("unix", api.DevicePluginPath+endpoint)
	if err != nil {
		log.Fatal(err)
	}
	server := grpc.NewServer()
	api.RegisterDevicePluginServer(server, plugin{})
	go func() { log.Fatal(server.Serve(listener)) }()
	conn, err := grpc.NewClient("unix://"+api.KubeletSocket, grpc.WithTransportCredentials(insecure.NewCredentials()))
	if err != nil {
		log.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	_, err = api.NewRegistrationClient(conn).Register(ctx, &api.RegisterRequest{Version: api.Version, Endpoint: endpoint, ResourceName: "lab.example/accel"})
	if err != nil {
		log.Fatal(err)
	}
	log.Print("registered single test device")
	select {}
}
